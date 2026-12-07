//! Lease rows for one person's Matrix operation.
//!
//! Ignored by default so `cargo test` stays offline. These tests do not call
//! a device. An expired lease does not cancel an HTTP request.

use std::sync::Arc;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use tokio::sync::Barrier;
use uuid::Uuid;
use vsmart_sync_lib::database::repositories::{
    MatrixOperation, MatrixOperationLeaseError, MatrixOperationLeaseView, NewSyncJob,
    SyncJobRepository, UserRepository, SET_USER,
};
use vsmart_sync_lib::database::{run_isolated_test, DatabaseError, DbPool, IsolatedDatabase};
use vsmart_sync_lib::domains::credentials::create_credential;
use vsmart_sync_lib::domains::devices::create_device;
use vsmart_sync_lib::domains::enrollments::create_enrollment;
use vsmart_sync_lib::domains::users::create_user;
use vsmart_sync_lib::SecretVault;

fn vault() -> SecretVault {
    SecretVault::from_key([91u8; 32]).expect("vault")
}

async fn person(db: &IsolatedDatabase) -> (UserRepository, Uuid) {
    let users = UserRepository::new(db.pool());
    let user = create_user(
        &users,
        &format!("Lease {}", &Uuid::new_v4().simple().to_string()[..8]),
    )
    .await
    .expect("user");
    db.track_user(user.id);
    (users, user.id)
}

async fn door(db: &IsolatedDatabase) -> Uuid {
    let devices = vsmart_sync_lib::database::repositories::DeviceRepository::new(db.pool());
    let host = format!(
        "10.{}.{}.{}",
        (Uuid::new_v4().as_u128() % 200) + 20,
        Uuid::new_v4().as_u128() % 200,
        Uuid::new_v4().as_u128() % 200
    );
    let device = create_device(
        &devices,
        &vault(),
        &format!("Door {}", Uuid::new_v4().simple()),
        &host,
        Some(80),
        None,
        "admin",
        "secret",
    )
    .await
    .expect("device");
    db.track_device(device.id);
    device.id
}

fn hour_after(now: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    now + ChronoDuration::hours(1)
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn an_idle_user_can_acquire_a_provision_lease() {
    run_isolated_test(|db| async move {
        let (users, user_id) = person(&db).await;
        let now = Utc::now();
        let until = hour_after(now);
        let lease = users
            .acquire_matrix_operation(user_id, MatrixOperation::Provision, now, until)
            .await
            .expect("acquire");
        assert_eq!(lease.operation, MatrixOperation::Provision);
        assert_eq!(lease.generation, 1);
        assert_eq!(lease.until, until);
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("read"),
            MatrixOperationLeaseView::Held(lease)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn an_unexpired_lease_rejects_another_acquire() {
    run_isolated_test(|db| async move {
        let (users, user_id) = person(&db).await;
        let now = Utc::now();
        let until = hour_after(now);
        let held = users
            .acquire_matrix_operation(user_id, MatrixOperation::Provision, now, until)
            .await
            .expect("first");
        let error = users
            .acquire_matrix_operation(user_id, MatrixOperation::Delete, now, hour_after(now))
            .await
            .expect_err("second");
        assert!(matches!(error, MatrixOperationLeaseError::Busy));
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("read"),
            MatrixOperationLeaseView::Held(held)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn an_expired_lease_can_be_acquired_again_at_a_newer_generation() {
    run_isolated_test(|db| async move {
        let (users, user_id) = person(&db).await;
        let now = Utc::now();
        let first = users
            .acquire_matrix_operation(user_id, MatrixOperation::Provision, now, hour_after(now))
            .await
            .expect("first");
        let past = now - ChronoDuration::hours(1);
        sqlx::query("UPDATE users SET matrix_operation_until = $2 WHERE id = $1")
            .bind(user_id)
            .bind(past)
            .execute(&db.pool())
            .await
            .expect("expire");
        let renewed = users
            .renew_matrix_operation(
                user_id,
                MatrixOperation::Provision,
                first.generation,
                now,
                hour_after(now),
            )
            .await
            .expect_err("expired renewal");
        assert!(matches!(renewed, MatrixOperationLeaseError::Expired));
        let second = users
            .acquire_matrix_operation(user_id, MatrixOperation::Delete, now, hour_after(now))
            .await
            .expect("second");
        assert_eq!(second.generation, first.generation + 1);
        assert_eq!(second.operation, MatrixOperation::Delete);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn renewal_keeps_the_same_generation() {
    run_isolated_test(|db| async move {
        let (users, user_id) = person(&db).await;
        let now = Utc::now();
        let first = users
            .acquire_matrix_operation(user_id, MatrixOperation::Delete, now, hour_after(now))
            .await
            .expect("acquire");
        let later = hour_after(hour_after(now));
        let renewed = users
            .renew_matrix_operation(
                user_id,
                MatrixOperation::Delete,
                first.generation,
                now,
                later,
            )
            .await
            .expect("renew");
        assert_eq!(renewed.generation, first.generation);
        assert_eq!(renewed.until, later);
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("read"),
            MatrixOperationLeaseView::Held(renewed)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn a_stale_generation_cannot_renew_or_release() {
    run_isolated_test(|db| async move {
        let (users, user_id) = person(&db).await;
        let now = Utc::now();
        let held = users
            .acquire_matrix_operation(user_id, MatrixOperation::Provision, now, hour_after(now))
            .await
            .expect("acquire");
        let renew = users
            .renew_matrix_operation(
                user_id,
                MatrixOperation::Provision,
                held.generation + 1,
                now,
                hour_after(hour_after(now)),
            )
            .await
            .expect_err("renew");
        assert!(matches!(renew, MatrixOperationLeaseError::Stale));
        let release = users
            .release_matrix_operation(user_id, MatrixOperation::Provision, held.generation - 1)
            .await
            .expect_err("release");
        assert!(matches!(release, MatrixOperationLeaseError::Stale));
        sqlx::query("UPDATE users SET matrix_operation_generation = matrix_operation_generation + 1 WHERE id = $1")
            .bind(user_id)
            .execute(&db.pool())
            .await
            .expect("replace generation");
        let after = users
            .release_matrix_operation(user_id, MatrixOperation::Provision, held.generation)
            .await
            .expect_err("old generation");
        assert!(matches!(after, MatrixOperationLeaseError::Stale));
        match users.matrix_operation_lease(user_id).await.expect("read") {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.generation, held.generation + 1);
                assert_eq!(lease.until, held.until);
            }
            other => panic!("lease was changed: {other:?}"),
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn a_matching_generation_release_clears_the_lease() {
    run_isolated_test(|db| async move {
        let (users, user_id) = person(&db).await;
        let now = Utc::now();
        let held = users
            .acquire_matrix_operation(user_id, MatrixOperation::Delete, now, hour_after(now))
            .await
            .expect("acquire");
        users
            .release_matrix_operation(user_id, MatrixOperation::Delete, held.generation)
            .await
            .expect("release");
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("read"),
            MatrixOperationLeaseView::Idle {
                generation: held.generation
            }
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn an_invalid_operation_value_is_rejected() {
    run_isolated_test(|db| async move {
        let (_users, user_id) = person(&db).await;
        let error = sqlx::query("UPDATE users SET matrix_operation = 'rewrite' WHERE id = $1")
            .bind(user_id)
            .execute(&db.pool())
            .await
            .expect_err("check");
        assert!(DatabaseError::Query(error).is_check_violation());
        let stored: Option<String> =
            sqlx::query_scalar("SELECT matrix_operation FROM users WHERE id = $1")
                .bind(user_id)
                .fetch_one(&db.pool())
                .await
                .expect("read");
        assert!(stored.is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn an_inconsistent_lease_is_not_overwritten() {
    run_isolated_test(|db| async move {
        let (users, user_id) = person(&db).await;
        sqlx::query(
            "UPDATE users SET matrix_operation = 'provision', matrix_operation_generation = 4 WHERE id = $1",
        )
        .bind(user_id)
        .execute(&db.pool())
        .await
        .expect("operation without expiry");
        let now = Utc::now();
        let acquire = users
            .acquire_matrix_operation(user_id, MatrixOperation::Delete, now, hour_after(now))
            .await
            .expect_err("acquire");
        assert!(matches!(acquire, MatrixOperationLeaseError::Inconsistent));
        let renew = users
            .renew_matrix_operation(user_id, MatrixOperation::Provision, 4, now, hour_after(now))
            .await
            .expect_err("renew");
        assert!(matches!(renew, MatrixOperationLeaseError::Inconsistent));
        let release = users
            .release_matrix_operation(user_id, MatrixOperation::Provision, 4)
            .await
            .expect_err("release");
        assert!(matches!(release, MatrixOperationLeaseError::Inconsistent));
        let operation: Option<String> =
            sqlx::query_scalar("SELECT matrix_operation FROM users WHERE id = $1")
                .bind(user_id)
                .fetch_one(&db.pool())
                .await
                .expect("operation");
        let until: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar("SELECT matrix_operation_until FROM users WHERE id = $1")
                .bind(user_id)
                .fetch_one(&db.pool())
                .await
                .expect("until");
        let generation: i64 =
            sqlx::query_scalar("SELECT matrix_operation_generation FROM users WHERE id = $1")
                .bind(user_id)
                .fetch_one(&db.pool())
                .await
                .expect("generation");
        assert_eq!(operation.as_deref(), Some("provision"));
        assert!(until.is_none());
        assert_eq!(generation, 4);

        sqlx::query(
            "UPDATE users SET matrix_operation = NULL, matrix_operation_until = $2 WHERE id = $1",
        )
        .bind(user_id)
        .bind(hour_after(now))
        .execute(&db.pool())
        .await
        .expect("expiry without operation");
        let again = users
            .acquire_matrix_operation(user_id, MatrixOperation::Provision, now, hour_after(now))
            .await
            .expect_err("acquire expiry only");
        assert!(matches!(again, MatrixOperationLeaseError::Inconsistent));
        let still: Option<String> =
            sqlx::query_scalar("SELECT matrix_operation FROM users WHERE id = $1")
                .bind(user_id)
                .fetch_one(&db.pool())
                .await
                .expect("operation");
        assert!(still.is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn the_deletion_marker_and_blocking_jobs_keep_their_meaning() {
    run_isolated_test(|db| async move {
        let (users, user_id) = person(&db).await;
        let now = Utc::now();
        sqlx::query("UPDATE users SET deletion_started_at = NOW() WHERE id = $1")
            .bind(user_id)
            .execute(&db.pool())
            .await
            .expect("marker");
        let marked = users
            .acquire_matrix_operation(user_id, MatrixOperation::Provision, now, hour_after(now))
            .await
            .expect_err("provision during deletion");
        assert!(matches!(marked, MatrixOperationLeaseError::DeletionStarted));
        let resumed = users
            .acquire_matrix_operation(user_id, MatrixOperation::Delete, now, hour_after(now))
            .await
            .expect("delete may take a free lease while the marker is set");
        users
            .release_matrix_operation(user_id, MatrixOperation::Delete, resumed.generation)
            .await
            .expect("release");
        sqlx::query("UPDATE users SET deletion_started_at = NULL WHERE id = $1")
            .bind(user_id)
            .execute(&db.pool())
            .await
            .expect("clear marker");

        let device_id = door(&db).await;
        let jobs = SyncJobRepository::new(db.pool());
        jobs.insert(
            &NewSyncJob {
                id: Uuid::new_v4(),
                device_id,
                user_id,
                enrollment_id: None,
                operation: SET_USER.to_string(),
                next_attempt_at: None,
            },
            now,
        )
        .await
        .expect("pending job");
        let blocked = users
            .acquire_matrix_operation(user_id, MatrixOperation::Delete, now, hour_after(now))
            .await
            .expect_err("blocking job");
        assert!(matches!(blocked, MatrixOperationLeaseError::Blocked));
        let provision = users
            .acquire_matrix_operation(user_id, MatrixOperation::Provision, now, hour_after(now))
            .await
            .expect("a blocking job does not stop provision");
        users
            .release_matrix_operation(user_id, MatrixOperation::Provision, provision.generation)
            .await
            .expect("release provision");
        sqlx::query("DELETE FROM sync_jobs WHERE user_id = $1")
            .bind(user_id)
            .execute(&db.pool())
            .await
            .expect("clear jobs");

        sqlx::query(
            r#"
            INSERT INTO sync_jobs (
                id, device_id, user_id, enrollment_id, operation, status,
                attempt_count, claim_generation, finished_at, created_at, updated_at
            )
            VALUES ($1, $2, $3, NULL, 'set_user', 'succeeded', 1, 1, NOW(), NOW(), NOW())
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(device_id)
        .bind(user_id)
        .execute(&db.pool())
        .await
        .expect("succeeded history");
        let history = users
            .acquire_matrix_operation(user_id, MatrixOperation::Delete, now, hour_after(now))
            .await
            .expect("succeeded history does not block delete");
        users
            .release_matrix_operation(user_id, MatrixOperation::Delete, history.generation)
            .await
            .expect("release history lease");
        sqlx::query("DELETE FROM sync_jobs WHERE user_id = $1")
            .bind(user_id)
            .execute(&db.pool())
            .await
            .expect("clear history");

        let other = create_user(&users, &format!("Other {}", Uuid::new_v4().simple()))
            .await
            .expect("other user");
        db.track_user(other.id);
        let credentials =
            vsmart_sync_lib::database::repositories::CredentialRepository::new(db.pool());
        let enrollments =
            vsmart_sync_lib::database::repositories::EnrollmentRepository::new(db.pool());
        let devices = vsmart_sync_lib::database::repositories::DeviceRepository::new(db.pool());
        let credential =
            create_credential(&credentials, &users, &vault(), user_id, "pin", "482913")
                .await
                .expect("pin");
        let enrollment = create_enrollment(
            &enrollments,
            &users,
            &credentials,
            &devices,
            user_id,
            credential.id,
            device_id,
        )
        .await
        .expect("enrollment");
        sqlx::query(
            r#"
            INSERT INTO sync_jobs (
                id, device_id, user_id, enrollment_id, operation, status,
                attempt_count, claim_generation, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, 'set_pin', 'pending', 0, 0, NOW(), NOW())
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(device_id)
        .bind(other.id)
        .bind(enrollment.id)
        .execute(&db.pool())
        .await
        .expect("enrollment job");
        let linked = users
            .acquire_matrix_operation(user_id, MatrixOperation::Delete, now, hour_after(now))
            .await
            .expect_err("enrollment job blocks delete");
        assert!(matches!(linked, MatrixOperationLeaseError::Blocked));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn two_connections_acquire_only_one_current_lease() {
    run_isolated_test(|db| async move {
        let (users, user_id) = person(&db).await;
        let arrived = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let first_users = users.clone();
        let first_arrived = Arc::clone(&arrived);
        let first_release = Arc::clone(&release);
        let now = Utc::now();
        let until = hour_after(now);
        let first = tokio::spawn(async move {
            first_users
                .acquire_matrix_operation_while(
                    user_id,
                    MatrixOperation::Provision,
                    now,
                    until,
                    async move {
                        first_arrived.wait().await;
                        first_release.wait().await;
                    },
                )
                .await
        });
        arrived.wait().await;
        let second_users = users.clone();
        let second = tokio::spawn(async move {
            second_users
                .acquire_matrix_operation(user_id, MatrixOperation::Delete, now, until)
                .await
        });
        wait_for_lock_wait(&db.pool()).await;
        release.wait().await;
        let won = first.await.expect("first task").expect("winner");
        let lost = second.await.expect("second task");
        assert!(matches!(lost, Err(MatrixOperationLeaseError::Busy)));
        assert_eq!(won.generation, 1);
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("read"),
            MatrixOperationLeaseView::Held(won)
        );
    })
    .await;
}

async fn wait_for_lock_wait(pool: &DbPool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)::bigint
            FROM pg_stat_activity
            WHERE wait_event_type = 'Lock'
              AND pid <> pg_backend_pid()
            "#,
        )
        .fetch_one(pool)
        .await
        .expect("lock waiters");
        if waiting >= 1 {
            return;
        }
        if std::time::Instant::now() > deadline {
            panic!("the second acquire did not wait on the user row");
        }
        tokio::task::yield_now().await;
    }
}
