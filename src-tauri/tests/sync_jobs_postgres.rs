//! Live PostgreSQL checks for durable sync jobs.
//!
//! Ignored by default so `cargo test` stays offline-friendly.

use std::sync::Arc;

use chrono::{Duration, Utc};
use uuid::Uuid;
use vsmart_sync_lib::database::repositories::{
    CredentialRepository, DeviceRepository, EnrollmentRepository, NewSyncJob, SyncJobError,
    SyncJobRepository, UserRepository, SET_PIN, SET_USER, STATUS_CLAIMED, STATUS_FAILED,
    STATUS_PENDING, STATUS_RETRY, STATUS_SUCCEEDED,
};
use vsmart_sync_lib::database::{run_isolated_test, DatabaseError, IsolatedDatabase};
use vsmart_sync_lib::domains::credentials::create_credential;
use vsmart_sync_lib::domains::devices::create_device;
use vsmart_sync_lib::domains::enrollments::create_enrollment;
use vsmart_sync_lib::domains::synchronization::SyncWorkerConfig;
use vsmart_sync_lib::domains::users::create_user;
use vsmart_sync_lib::SecretVault;

fn test_vault() -> SecretVault {
    SecretVault::from_key([91u8; 32]).expect("vault")
}

struct Fixture {
    jobs: SyncJobRepository,
    users: UserRepository,
    devices: DeviceRepository,
    credentials: CredentialRepository,
    enrollments: EnrollmentRepository,
    user_id: Uuid,
    device_id: Uuid,
}

async fn setup(db: &IsolatedDatabase) -> Fixture {
    let pool = db.pool();
    let users = UserRepository::new(pool.clone());
    let devices = DeviceRepository::new(pool.clone());
    let credentials = CredentialRepository::new(pool.clone());
    let enrollments = EnrollmentRepository::new(pool.clone());
    let jobs = SyncJobRepository::new(pool);
    let vault = test_vault();

    let user = create_user(&users, &format!("Sync User {}", Uuid::new_v4()))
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
        "secret",
    )
    .await
    .expect("device");
    db.track_user(user.id);
    db.track_device(device.id);

    Fixture {
        jobs,
        users,
        devices,
        credentials,
        enrollments,
        user_id: user.id,
        device_id: device.id,
    }
}

fn new_job(device_id: Uuid, user_id: Uuid, operation: &str) -> NewSyncJob {
    NewSyncJob {
        id: Uuid::new_v4(),
        device_id,
        user_id,
        enrollment_id: None,
        operation: operation.to_string(),
        next_attempt_at: None,
    }
}

fn assert_rejected(error: SyncJobError) {
    assert!(matches!(error, SyncJobError::Rejected));
}

fn assert_conflict(error: SyncJobError) {
    assert!(matches!(error, SyncJobError::Conflict));
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn sync_job_inserts_and_filters_by_device_and_status() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let now = Utc::now();
        let inserted = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, SET_USER), now)
            .await
            .expect("insert");
        assert_eq!(inserted.status, STATUS_PENDING);
        assert_eq!(inserted.attempt_count, 0);
        assert!(inserted.last_error_code.is_none());
        assert!(inserted.enrollment_id.is_none());

        let pending = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_PENDING, 10)
            .await
            .expect("find");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, inserted.id);

        let other_device = Uuid::new_v4();
        let elsewhere = fx
            .jobs
            .find_by_device_and_status(other_device, STATUS_PENDING, 10)
            .await
            .expect("other device");
        assert!(elsewhere.is_empty());

        let claimed = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_CLAIMED, 10)
            .await
            .expect("claimed");
        assert!(claimed.is_empty());

        let rejected = fx
            .jobs
            .find_by_device_and_status(fx.device_id, "running", 10)
            .await
            .expect_err("bad status");
        assert_rejected(rejected);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn sync_job_rejects_unknown_operation_and_status() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let now = Utc::now();
        let rejected = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, "enrolluser"), now)
            .await
            .expect_err("operation");
        assert_rejected(rejected);

        let missing = fx
            .jobs
            .insert(&new_job(Uuid::new_v4(), Uuid::new_v4(), SET_USER), now)
            .await
            .expect_err("foreign key");
        assert_rejected(missing);

        let pool = db.pool();
        let bad_status = sqlx::query(
            r#"
            INSERT INTO sync_jobs (
                id, device_id, user_id, enrollment_id, operation, status,
                attempt_count, next_attempt_at, last_error_code, claimed_at,
                finished_at, created_at, updated_at
            )
            VALUES ($1, $2, $3, NULL, 'set_user', 'running', 0, NULL, NULL, NULL, NULL, $4, $4)
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(fx.device_id)
        .bind(fx.user_id)
        .bind(now)
        .execute(&pool)
        .await
        .expect_err("status check");
        assert!(DatabaseError::Query(bad_status).is_check_violation());

        let bad_operation = sqlx::query(
            r#"
            INSERT INTO sync_jobs (
                id, device_id, user_id, enrollment_id, operation, status,
                attempt_count, next_attempt_at, last_error_code, claimed_at,
                finished_at, created_at, updated_at
            )
            VALUES ($1, $2, $3, NULL, 'enrolluser', 'pending', 0, NULL, NULL, NULL, NULL, $4, $4)
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(fx.device_id)
        .bind(fx.user_id)
        .bind(now)
        .execute(&pool)
        .await
        .expect_err("operation check");
        assert!(DatabaseError::Query(bad_operation).is_check_violation());

        let bad_code = sqlx::query(
            r#"
            INSERT INTO sync_jobs (
                id, device_id, user_id, enrollment_id, operation, status,
                attempt_count, next_attempt_at, last_error_code, claimed_at,
                finished_at, created_at, updated_at
            )
            VALUES (
                $1, $2, $3, NULL, 'set_user', 'failed', 1, NULL,
                'password=secret', NULL, $4, $4, $4
            )
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(fx.device_id)
        .bind(fx.user_id)
        .bind(now)
        .execute(&pool)
        .await
        .expect_err("error code check");
        assert!(DatabaseError::Query(bad_code).is_check_violation());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn sync_job_allows_one_active_job_per_identity() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let now = Utc::now();
        let vault = test_vault();
        let first = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, SET_USER), now)
            .await
            .expect("first");
        let duplicate = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, SET_USER), now)
            .await
            .expect_err("duplicate");
        assert_conflict(duplicate);

        let pin = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, SET_PIN), now)
            .await
            .expect("other operation");
        assert_ne!(pin.id, first.id);

        let claimed = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("claim");
        assert_eq!(claimed.len(), 1);
        fx.jobs
            .record_success(claimed[0].id, claimed[0].claim_generation, now)
            .await
            .expect("success")
            .expect("claimed row");
        let again = fx
            .jobs
            .insert(
                &new_job(fx.device_id, fx.user_id, claimed[0].operation.as_str()),
                now,
            )
            .await
            .expect("after success");
        assert_ne!(again.id, claimed[0].id);

        let host = format!(
            "10.{}.{}.{}",
            (Uuid::new_v4().as_u128() % 200) + 20,
            Uuid::new_v4().as_u128() % 200,
            Uuid::new_v4().as_u128() % 200
        );
        let other = create_device(
            &fx.devices,
            &vault,
            &format!("Door {}", Uuid::new_v4()),
            &host,
            Some(80),
            None,
            "admin",
            "secret",
        )
        .await
        .expect("other device");
        db.track_device(other.id);
        fx.jobs
            .insert(&new_job(other.id, fx.user_id, SET_USER), now)
            .await
            .expect("other device job");

        let credential = create_credential(
            &fx.credentials,
            &fx.users,
            &vault,
            fx.user_id,
            "pin",
            "1234",
        )
        .await
        .expect("credential");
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
        let mut tied_user = new_job(fx.device_id, fx.user_id, SET_USER);
        tied_user.enrollment_id = Some(enrollment.id);
        let user_conflict = fx
            .jobs
            .insert(&tied_user, now)
            .await
            .expect_err("set_user ignores enrollment");
        assert_conflict(user_conflict);
        let mut tied_pin = new_job(fx.device_id, fx.user_id, SET_PIN);
        tied_pin.enrollment_id = Some(enrollment.id);
        let pin_conflict = fx
            .jobs
            .insert(&tied_pin, now)
            .await
            .expect_err("set_pin ignores enrollment");
        assert_conflict(pin_conflict);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn sync_job_concurrent_claims_take_a_row_once() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let now = Utc::now();
        let job = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, SET_USER), now)
            .await
            .expect("insert");
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let left_repo = SyncJobRepository::new(db.pool());
        let right_repo = SyncJobRepository::new(db.pool());
        let left_barrier = Arc::clone(&barrier);
        let (left, right) = tokio::join!(
            async move {
                left_barrier.wait().await;
                left_repo
                    .claim_eligible(Some(fx.device_id), now, 1)
                    .await
                    .expect("left")
            },
            async move {
                barrier.wait().await;
                right_repo
                    .claim_eligible(Some(fx.device_id), now, 1)
                    .await
                    .expect("right")
            }
        );
        let claimed: Vec<_> = left.into_iter().chain(right).collect();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, job.id);
        assert_eq!(claimed[0].status, STATUS_CLAIMED);
        assert_eq!(claimed[0].attempt_count, 1);
        assert_eq!(claimed[0].claim_generation, 1);
        assert!(claimed[0].claimed_at.is_some());

        let second = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("second");
        assert!(second.is_empty());

        let other = fx
            .jobs
            .claim_eligible(Some(Uuid::new_v4()), now, 1)
            .await
            .expect("other device");
        assert!(other.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn sync_job_expired_claim_can_be_claimed_again() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let now = Utc::now();
        let stale_at = now - Duration::minutes(30);
        let stale = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, SET_PIN), stale_at)
            .await
            .expect("stale");
        let stale_claim = fx
            .jobs
            .claim_eligible(Some(fx.device_id), stale_at, 1)
            .await
            .expect("stale claim");
        assert_eq!(stale_claim.len(), 1);
        assert_eq!(stale_claim[0].id, stale.id);
        assert_eq!(stale_claim[0].attempt_count, 1);
        let fresh = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, SET_USER), now)
            .await
            .expect("fresh");
        let fresh_claim = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("fresh claim");
        assert_eq!(fresh_claim.len(), 1);
        assert_eq!(fresh_claim[0].id, fresh.id);

        let recovered = fx
            .jobs
            .recover_expired_claims(now - Duration::minutes(15), now, None)
            .await
            .expect("recover");
        assert_eq!(recovered, 1);

        let pending = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_PENDING, 10)
            .await
            .expect("pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, stale.id);
        assert_eq!(pending[0].attempt_count, 1);
        assert!(pending[0].claimed_at.is_none());

        let still_claimed = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_CLAIMED, 10)
            .await
            .expect("still claimed");
        assert_eq!(still_claimed.len(), 1);
        assert_eq!(still_claimed[0].id, fresh.id);

        let reclaimed = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("reclaim");
        assert_eq!(reclaimed.len(), 1);
        assert_eq!(reclaimed[0].id, stale.id);
        assert_eq!(reclaimed[0].attempt_count, 2);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn sync_job_records_success_retry_and_permanent_failure() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let now = Utc::now();
        let job = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, SET_USER), now)
            .await
            .expect("insert");
        let premature = fx
            .jobs
            .record_success(job.id, job.claim_generation, now)
            .await
            .expect("not claimed");
        assert!(premature.is_none());

        let claimed = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("claim");
        let secret = fx
            .jobs
            .record_failure(
                claimed[0].id,
                claimed[0].claim_generation,
                now,
                "password=secret",
            )
            .await
            .expect_err("secret");
        assert_rejected(secret);
        let body = fx
            .jobs
            .record_retry(
                claimed[0].id,
                claimed[0].claim_generation,
                now,
                now,
                "Response-Code=19 body",
            )
            .await
            .expect_err("body");
        assert_rejected(body);
        let still_claimed = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_CLAIMED, 10)
            .await
            .expect("unchanged");
        assert_eq!(still_claimed.len(), 1);
        assert!(still_claimed[0].last_error_code.is_none());

        let later = now + Duration::hours(1);
        let retry = fx
            .jobs
            .record_retry(
                claimed[0].id,
                claimed[0].claim_generation,
                now,
                later,
                "MATRIX_TIMEOUT",
            )
            .await
            .expect("retry")
            .expect("row");
        assert_eq!(retry.status, STATUS_RETRY);
        assert_eq!(retry.last_error_code.as_deref(), Some("MATRIX_TIMEOUT"));
        assert_eq!(retry.next_attempt_at, Some(later));
        assert!(retry.claimed_at.is_none());
        assert_eq!(retry.attempt_count, 1);

        let early = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("early");
        assert!(early.is_empty());
        let due = fx
            .jobs
            .claim_eligible(Some(fx.device_id), later, 1)
            .await
            .expect("due");
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].attempt_count, 2);

        let failed = fx
            .jobs
            .record_failure(
                due[0].id,
                due[0].claim_generation,
                later,
                "MATRIX_AUTH_FAILED",
            )
            .await
            .expect("fail")
            .expect("failed row");
        assert_eq!(failed.status, STATUS_FAILED);
        assert_eq!(
            failed.last_error_code.as_deref(),
            Some("MATRIX_AUTH_FAILED")
        );
        assert!(failed.finished_at.is_some());
        assert!(failed.claimed_at.is_none());
        let second_fail = fx
            .jobs
            .record_failure(
                due[0].id,
                due[0].claim_generation,
                later,
                "MATRIX_AUTH_FAILED",
            )
            .await
            .expect("second");
        assert!(second_fail.is_none());

        let next = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, SET_USER), later)
            .await
            .expect("next");
        let claimed_next = fx
            .jobs
            .claim_eligible(Some(fx.device_id), later, 1)
            .await
            .expect("claim next");
        let succeeded = fx
            .jobs
            .record_success(claimed_next[0].id, claimed_next[0].claim_generation, later)
            .await
            .expect("success")
            .expect("succeeded");
        assert_eq!(succeeded.id, next.id);
        assert_eq!(succeeded.status, STATUS_SUCCEEDED);
        assert!(succeeded.last_error_code.is_none());
        assert!(succeeded.finished_at.is_some());
        let repeat = fx
            .jobs
            .record_success(next.id, claimed_next[0].claim_generation, later)
            .await
            .expect("repeat");
        assert!(repeat.is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn sync_job_stale_claim_cannot_finish_after_a_new_claim() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let now = Utc::now();
        let lease =
            SyncWorkerConfig::try_new(std::time::Duration::from_secs(30 * 60)).expect("lease");
        let job = fx
            .jobs
            .insert(&new_job(fx.device_id, fx.user_id, SET_USER), now)
            .await
            .expect("insert");
        assert_eq!(job.claim_generation, 0);

        let stale_at = now - Duration::hours(2);
        let first = fx
            .jobs
            .claim_eligible(Some(fx.device_id), stale_at, 1)
            .await
            .expect("first claim");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].claim_generation, 1);
        let stale_generation = first[0].claim_generation;

        let recovered = fx
            .jobs
            .recover_expired_claims(lease.expired_before(now), now, None)
            .await
            .expect("recover");
        assert_eq!(recovered, 1);
        let after_recovery = fx
            .jobs
            .record_success(first[0].id, stale_generation, now)
            .await
            .expect("stale after recovery");
        assert!(after_recovery.is_none());

        let second = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("second claim");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, first[0].id);
        assert!(second[0].claim_generation > stale_generation);

        let stale_success = fx
            .jobs
            .record_success(second[0].id, stale_generation, now)
            .await
            .expect("stale success");
        assert!(stale_success.is_none());
        let stale_retry = fx
            .jobs
            .record_retry(
                second[0].id,
                stale_generation,
                now,
                now + Duration::minutes(5),
                "MATRIX_TIMEOUT",
            )
            .await
            .expect("stale retry");
        assert!(stale_retry.is_none());
        let stale_failure = fx
            .jobs
            .record_failure(second[0].id, stale_generation, now, "MATRIX_AUTH_FAILED")
            .await
            .expect("stale failure");
        assert!(stale_failure.is_none());

        let owned = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_CLAIMED, 10)
            .await
            .expect("still claimed");
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].id, second[0].id);
        assert_eq!(owned[0].claim_generation, second[0].claim_generation);
        assert!(owned[0].last_error_code.is_none());

        let finished = fx
            .jobs
            .record_success(second[0].id, second[0].claim_generation, now)
            .await
            .expect("owner success")
            .expect("owned row");
        assert_eq!(finished.status, STATUS_SUCCEEDED);
    })
    .await;
}
