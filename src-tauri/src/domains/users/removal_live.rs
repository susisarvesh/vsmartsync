//! Person deletion stops before Matrix when a sync job can still run.
//! Succeeded history is removed with the person after the device delete.
//!
//! Ignored by default so `cargo test` stays offline. The HTTP stand-in is
//! local. These tests do not talk to a physical COSEC device.

use crate::database::models::EnrollmentSessionWriteRecord;
use crate::database::repositories::SyncJobError;
use crate::database::repositories::{
    CredentialRepository, DeviceRepository, DeviceUserRepository, EnrollmentRepository,
    EnrollmentSessionRepository, MatrixOperation, MatrixOperationLeaseError,
    MatrixOperationLeaseView, NewSyncJob, SyncJobRepository, UserDeviceRepository, UserRepository,
    SET_PIN, SET_USER, STATUS_CLAIMED, STATUS_FAILED, STATUS_PENDING, STATUS_RETRY,
    STATUS_SUCCEEDED,
};
use crate::database::{run_isolated_test, IsolatedDatabase};
use crate::domains::credentials::create_credential;
use crate::domains::device_users::ensure_mapping;
use crate::domains::devices::create_device;
use crate::domains::enrollments::{create_enrollment, DeviceEnrollmentGate};
use crate::domains::synchronization::{
    retry_sync_job, run_once, shutdown_channel, DeviceCallGate, SyncContext, SyncRetryError,
    SyncWorkerConfig,
};
use crate::domains::user_devices::assign_user_device;
use crate::domains::users::removal::{
    delete_user_before_local_commit, delete_user_before_next_device,
};
use crate::domains::users::{create_user, delete_user, UserError};
use crate::matrix::MatrixAdapter;
use crate::SecretVault;
use chrono::{Duration, Utc};
use std::sync::Arc;
use tokio::sync::Barrier;
use uuid::Uuid;
use wiremock::matchers::{basic_auth, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PASSWORD: &str = "secret";

fn test_vault() -> SecretVault {
    SecretVault::from_key([91u8; 32]).expect("vault")
}

struct Repos {
    users: UserRepository,
    devices: DeviceRepository,
    device_users: DeviceUserRepository,
    assignments: UserDeviceRepository,
    credentials: CredentialRepository,
    enrollments: EnrollmentRepository,
    sessions: EnrollmentSessionRepository,
    jobs: SyncJobRepository,
}

fn repos(db: &IsolatedDatabase) -> Repos {
    let pool = db.pool();
    Repos {
        users: UserRepository::new(pool.clone()),
        devices: DeviceRepository::new(pool.clone()),
        device_users: DeviceUserRepository::new(pool.clone()),
        assignments: UserDeviceRepository::new(pool.clone()),
        credentials: CredentialRepository::new(pool.clone()),
        enrollments: EnrollmentRepository::new(pool.clone()),
        sessions: EnrollmentSessionRepository::new(pool.clone()),
        jobs: SyncJobRepository::new(pool),
    }
}

async fn add_user(db: &IsolatedDatabase, users: &UserRepository) -> Uuid {
    let user = create_user(users, &format!("Person {}", Uuid::new_v4()))
        .await
        .expect("user");
    db.track_user(user.id);
    user.id
}

async fn add_device(db: &IsolatedDatabase, devices: &DeviceRepository, port: u16) -> Uuid {
    let device = create_device(
        devices,
        &test_vault(),
        &format!("Door {}", Uuid::new_v4()),
        "127.0.0.1",
        Some(i32::from(port)),
        None,
        "admin",
        PASSWORD,
    )
    .await
    .expect("device");
    db.track_device(device.id);
    device.id
}

async fn delete_person(
    repos: &Repos,
    matrix: &MatrixAdapter,
    user_id: Uuid,
) -> Result<(), UserError> {
    delete_user(
        &repos.users,
        &repos.devices,
        &repos.device_users,
        &repos.assignments,
        &repos.credentials,
        &repos.enrollments,
        &repos.sessions,
        &repos.jobs,
        &test_vault(),
        matrix,
        user_id,
    )
    .await
}

async fn put_job_in_status(jobs: &SyncJobRepository, device_id: Uuid, user_id: Uuid, status: &str) {
    let now = Utc::now();
    let inserted = jobs
        .insert(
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
        .expect("insert job");
    if status == STATUS_PENDING {
        return;
    }
    let claimed = jobs
        .claim_due_per_device(now, 1, Some(&[device_id]))
        .await
        .expect("claim")
        .into_iter()
        .find(|job| job.id == inserted.id)
        .expect("claimed the inserted job");
    match status {
        STATUS_CLAIMED => {}
        STATUS_RETRY => {
            jobs.record_retry(
                claimed.id,
                claimed.claim_generation,
                now,
                now + Duration::seconds(30),
                "MATRIX_TIMEOUT",
            )
            .await
            .expect("retry");
        }
        STATUS_FAILED => {
            jobs.record_failure(
                claimed.id,
                claimed.claim_generation,
                now,
                "MATRIX_API_ERROR",
            )
            .await
            .expect("failure");
        }
        STATUS_SUCCEEDED => {
            jobs.record_success(claimed.id, claimed.claim_generation, now)
                .await
                .expect("success");
        }
        _ => panic!("unexpected status"),
    }
}

async fn stamp_mapping_order(
    db: &IsolatedDatabase,
    user_id: Uuid,
    first_device: Uuid,
    second_device: Uuid,
) {
    let now = Utc::now();
    sqlx::query("UPDATE device_users SET created_at = $3 WHERE user_id = $1 AND device_id = $2")
        .bind(user_id)
        .bind(first_device)
        .bind(now - Duration::seconds(60))
        .execute(&db.pool())
        .await
        .expect("first mapping order");
    sqlx::query("UPDATE device_users SET created_at = $3 WHERE user_id = $1 AND device_id = $2")
        .bind(user_id)
        .bind(second_device)
        .bind(now)
        .execute(&db.pool())
        .await
        .expect("second mapping order");
}

async fn seed_deletion_marker(db: &IsolatedDatabase, user_id: Uuid) {
    sqlx::query("UPDATE users SET deletion_started_at = NOW() WHERE id = $1")
        .bind(user_id)
        .execute(&db.pool())
        .await
        .expect("marker");
}

async fn mount_delete(server: &MockServer, body: &str) {
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .and(query_param("action", "delete"))
        .and(basic_auth("admin", PASSWORD))
        .respond_with(ResponseTemplate::new(200).set_body_string(body.to_string()))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .respond_with(
            ResponseTemplate::new(401).insert_header("WWW-Authenticate", "Basic realm=\"device\""),
        )
        .with_priority(2)
        .mount(server)
        .await;
}

fn delete_was_requested(requests: &[wiremock::Request]) -> bool {
    requests.iter().any(|request| {
        request.url.path() == "/device.cgi/users"
            && request
                .url
                .query()
                .is_some_and(|query| query.contains("action=delete"))
    })
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn runnable_sync_job_blocks_delete_before_matrix() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let matrix = MatrixAdapter::new().expect("matrix");
        // Keep every stand-in alive so a later door does not reuse a port
        // that already belongs to a device row from an earlier status.
        let mut servers = Vec::new();
        for status in [STATUS_PENDING, STATUS_CLAIMED, STATUS_RETRY, STATUS_FAILED] {
            let server = MockServer::start().await;
            let user_id = add_user(&db, &repos.users).await;
            let device_id = add_device(&db, &repos.devices, server.address().port()).await;
            ensure_mapping(
                &repos.device_users,
                &repos.users,
                &repos.devices,
                user_id,
                device_id,
            )
            .await
            .expect("mapping");
            put_job_in_status(&repos.jobs, device_id, user_id, status).await;

            let error = delete_person(&repos, &matrix, user_id)
                .await
                .expect_err("sync job blocks delete");
            assert_eq!(error, UserError::HasSyncJobs);
            assert!(repos
                .users
                .find_by_id(user_id)
                .await
                .expect("user")
                .is_some());
            assert!(repos
                .device_users
                .find_by_user_and_device(user_id, device_id)
                .await
                .expect("mapping")
                .is_some());
            let requests = server.received_requests().await.expect("requests");
            assert!(requests.is_empty(), "{status} delete contacted the device");
            assert_eq!(
                repos
                    .users
                    .matrix_operation_lease(user_id)
                    .await
                    .expect("lease"),
                MatrixOperationLeaseView::Idle { generation: 0 }
            );
            servers.push(server);
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn user_without_mappings_or_jobs_is_deleted_locally_without_http() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let matrix = MatrixAdapter::new().expect("matrix");

        delete_person(&repos, &matrix, user_id)
            .await
            .expect("local delete");
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_none());
        assert!(repos
            .device_users
            .list_for_user(user_id)
            .await
            .expect("mappings")
            .is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn mapped_user_without_a_job_is_still_deleted_on_the_device() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/users"))
            .and(query_param("action", "delete"))
            .and(basic_auth("admin", PASSWORD))
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/users"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        let matrix = MatrixAdapter::new().expect("matrix");

        delete_person(&repos, &matrix, user_id)
            .await
            .expect("device delete");
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_none());
        let requests = server.received_requests().await.expect("requests");
        assert!(delete_was_requested(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn succeeded_history_is_removed_after_the_device_delete() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/users"))
            .and(query_param("action", "delete"))
            .and(basic_auth("admin", PASSWORD))
            .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/device.cgi/users"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Basic realm=\"device\""),
            )
            .with_priority(2)
            .mount(&server)
            .await;

        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        put_job_in_status(&repos.jobs, device_id, user_id, STATUS_SUCCEEDED).await;
        let matrix = MatrixAdapter::new().expect("matrix");

        delete_person(&repos, &matrix, user_id)
            .await
            .expect("delete");
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_none());
        let remaining = repos
            .jobs
            .statuses_for(device_id, user_id, SET_USER)
            .await
            .expect("jobs");
        assert!(remaining.is_empty());
        let requests = server.received_requests().await.expect("requests");
        assert!(delete_was_requested(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn job_on_another_user_still_blocks_when_it_references_this_enrollment() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let server = MockServer::start().await;
        let person_id = add_user(&db, &repos.users).await;
        let other_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            person_id,
            device_id,
        )
        .await
        .expect("mapping");
        let credential = create_credential(
            &repos.credentials,
            &repos.users,
            &test_vault(),
            person_id,
            "pin",
            "482913",
        )
        .await
        .expect("credential");
        let enrollment = create_enrollment(
            &repos.enrollments,
            &repos.users,
            &repos.credentials,
            &repos.devices,
            person_id,
            credential.id,
            device_id,
        )
        .await
        .expect("enrollment");
        let now = Utc::now();
        sqlx::query(
            r#"
            INSERT INTO sync_jobs (
                id, device_id, user_id, enrollment_id, operation, status,
                attempt_count, claim_generation, next_attempt_at, last_error_code,
                claimed_at, finished_at, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, 'pending', 0, 0, NULL, NULL, NULL, NULL, $6, $6)
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(device_id)
        .bind(other_id)
        .bind(enrollment.id)
        .bind(SET_PIN)
        .bind(now)
        .execute(&db.pool())
        .await
        .expect("legacy cross-user job");

        let matrix = MatrixAdapter::new().expect("matrix");
        let error = delete_person(&repos, &matrix, person_id)
            .await
            .expect_err("enrollment reference blocks delete");
        assert_eq!(error, UserError::HasSyncJobs);
        assert!(repos
            .users
            .find_by_id(person_id)
            .await
            .expect("user")
            .is_some());
        let requests = server.received_requests().await.expect("requests");
        assert!(requests.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn blocking_job_after_device_success_keeps_the_person_and_history() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let server = MockServer::start().await;
        mount_delete(&server, "Response-Code=0").await;
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        put_job_in_status(&repos.jobs, device_id, user_id, STATUS_SUCCEEDED).await;
        let matrix = MatrixAdapter::new().expect("matrix");

        let error = delete_user_before_local_commit(
            &repos.users,
            &repos.devices,
            &repos.device_users,
            &repos.assignments,
            &repos.credentials,
            &repos.enrollments,
            &repos.sessions,
            &repos.jobs,
            &test_vault(),
            &matrix,
            user_id,
            std::future::ready(()),
            async {
                let now = Utc::now();
                sqlx::query(
                    r#"
                    INSERT INTO sync_jobs (
                        id, device_id, user_id, enrollment_id, operation, status,
                        attempt_count, claim_generation, next_attempt_at, last_error_code,
                        claimed_at, finished_at, created_at, updated_at
                    )
                    VALUES ($1, $2, $3, NULL, $4, 'pending', 0, 0, NULL, NULL, NULL, NULL, $5, $5)
                    "#,
                )
                .bind(Uuid::new_v4())
                .bind(device_id)
                .bind(user_id)
                .bind(SET_USER)
                .bind(now)
                .execute(&db.pool())
                .await
                .expect("pending job");
            },
        )
        .await
        .expect_err("blocking job aborts local cleanup");

        assert_eq!(error, UserError::HasSyncJobs);
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_none());
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_some());
        let statuses = repos
            .jobs
            .statuses_for(device_id, user_id, SET_USER)
            .await
            .expect("jobs");
        assert!(statuses.iter().any(|status| status == STATUS_SUCCEEDED));
        assert!(statuses.iter().any(|status| status == STATUS_PENDING));
        let requests = server.received_requests().await.expect("requests");
        assert!(delete_was_requested(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn later_local_delete_failure_rolls_back_the_cleanup() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let server = MockServer::start().await;
        mount_delete(&server, "Response-Code=0").await;
        let person_id = add_user(&db, &repos.users).await;
        let other_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            person_id,
            device_id,
        )
        .await
        .expect("mapping");
        let credential = create_credential(
            &repos.credentials,
            &repos.users,
            &test_vault(),
            person_id,
            "pin",
            "482913",
        )
        .await
        .expect("credential");
        let enrollment = create_enrollment(
            &repos.enrollments,
            &repos.users,
            &repos.credentials,
            &repos.devices,
            person_id,
            credential.id,
            device_id,
        )
        .await
        .expect("enrollment");
        put_job_in_status(&repos.jobs, device_id, person_id, STATUS_SUCCEEDED).await;
        let now = Utc::now();
        let session_id = Uuid::new_v4();
        repos
            .sessions
            .insert(&EnrollmentSessionWriteRecord {
                id: session_id,
                user_id: other_id,
                device_id,
                enroll_type: "biometric".to_string(),
                status: "failed".to_string(),
                started_at: now,
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("session");
        sqlx::query("UPDATE enrollment_sessions SET credential_id = $2 WHERE id = $1")
            .bind(session_id)
            .bind(credential.id)
            .execute(&db.pool())
            .await
            .expect("credential reference");

        let matrix = MatrixAdapter::new().expect("matrix");
        let error = delete_person(&repos, &matrix, person_id)
            .await
            .expect_err("credential reference fails the later delete");
        assert_eq!(error, UserError::Unavailable);
        assert!(repos
            .users
            .find_by_id(person_id)
            .await
            .expect("user")
            .is_some());
        assert!(repos
            .enrollments
            .find_by_id(enrollment.id)
            .await
            .expect("enrollment")
            .is_some());
        assert!(repos
            .credentials
            .find_by_id(credential.id)
            .await
            .expect("credential")
            .is_some());
        let statuses = repos
            .jobs
            .statuses_for(device_id, person_id, SET_USER)
            .await
            .expect("jobs");
        assert_eq!(statuses, vec![STATUS_SUCCEEDED.to_string()]);
        assert!(repos
            .sessions
            .find_by_id(session_id)
            .await
            .expect("session")
            .is_some());
        let requests = server.received_requests().await.expect("requests");
        assert!(delete_was_requested(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn successful_multi_device_delete_removes_local_records_together() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let first = MockServer::start().await;
        let second = MockServer::start().await;
        mount_delete(&first, "Response-Code=0").await;
        mount_delete(&second, "Response-Code=0").await;
        let user_id = add_user(&db, &repos.users).await;
        let first_device = add_device(&db, &repos.devices, first.address().port()).await;
        let second_device = add_device(&db, &repos.devices, second.address().port()).await;
        for device_id in [first_device, second_device] {
            ensure_mapping(
                &repos.device_users,
                &repos.users,
                &repos.devices,
                user_id,
                device_id,
            )
            .await
            .expect("mapping");
            assign_user_device(
                &repos.users,
                &repos.devices,
                &repos.assignments,
                user_id,
                device_id,
            )
            .await
            .expect("assignment");
        }
        stamp_mapping_order(&db, user_id, first_device, second_device).await;
        let credential = create_credential(
            &repos.credentials,
            &repos.users,
            &test_vault(),
            user_id,
            "pin",
            "482913",
        )
        .await
        .expect("credential");
        let enrollment = create_enrollment(
            &repos.enrollments,
            &repos.users,
            &repos.credentials,
            &repos.devices,
            user_id,
            credential.id,
            first_device,
        )
        .await
        .expect("enrollment");
        let now = Utc::now();
        let session_id = Uuid::new_v4();
        repos
            .sessions
            .insert(&EnrollmentSessionWriteRecord {
                id: session_id,
                user_id,
                device_id: first_device,
                enroll_type: "biometric".to_string(),
                status: "success".to_string(),
                started_at: now,
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("session");
        put_job_in_status(&repos.jobs, first_device, user_id, STATUS_SUCCEEDED).await;
        let matrix = MatrixAdapter::new().expect("matrix");

        delete_person(&repos, &matrix, user_id)
            .await
            .expect("delete");
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_none());
        assert!(repos
            .credentials
            .find_by_id(credential.id)
            .await
            .expect("credential")
            .is_none());
        assert!(repos
            .enrollments
            .find_by_id(enrollment.id)
            .await
            .expect("enrollment")
            .is_none());
        assert!(repos
            .sessions
            .find_by_id(session_id)
            .await
            .expect("session")
            .is_none());
        assert!(repos
            .device_users
            .list_for_user(user_id)
            .await
            .expect("mappings")
            .is_empty());
        assert!(repos
            .assignments
            .list_for_user(user_id)
            .await
            .expect("assignments")
            .is_empty());
        let statuses = repos
            .jobs
            .statuses_for(first_device, user_id, SET_USER)
            .await
            .expect("jobs");
        assert!(statuses.is_empty());
        assert!(delete_was_requested(
            &first.received_requests().await.expect("first")
        ));
        assert!(delete_was_requested(
            &second.received_requests().await.expect("second")
        ));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn device_failure_after_an_accepted_delete_keeps_local_records() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let first = MockServer::start().await;
        let second = MockServer::start().await;
        mount_delete(&first, "Response-Code=0").await;
        mount_delete(&second, "Response-Code=24").await;
        let user_id = add_user(&db, &repos.users).await;
        let first_device = add_device(&db, &repos.devices, first.address().port()).await;
        let second_device = add_device(&db, &repos.devices, second.address().port()).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            first_device,
        )
        .await
        .expect("first mapping");
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            second_device,
        )
        .await
        .expect("second mapping");
        stamp_mapping_order(&db, user_id, first_device, second_device).await;
        put_job_in_status(&repos.jobs, first_device, user_id, STATUS_SUCCEEDED).await;
        let matrix = MatrixAdapter::new().expect("matrix");

        let error = delete_person(&repos, &matrix, user_id)
            .await
            .expect_err("second door rejects delete");
        assert_eq!(error, UserError::ApiError { code: 24 });
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_none());
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_some());
        assert_eq!(
            repos
                .device_users
                .list_for_user(user_id)
                .await
                .expect("mappings")
                .len(),
            2
        );
        let statuses = repos
            .jobs
            .statuses_for(first_device, user_id, SET_USER)
            .await
            .expect("jobs");
        assert_eq!(statuses, vec![STATUS_SUCCEEDED.to_string()]);
        assert!(delete_was_requested(
            &first.received_requests().await.expect("first")
        ));
        assert!(delete_was_requested(
            &second.received_requests().await.expect("second")
        ));
        assert_eq!(
            repos
                .users
                .matrix_operation_lease(user_id)
                .await
                .expect("lease"),
            MatrixOperationLeaseView::Idle { generation: 1 }
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn deletion_marker_rejects_a_new_job_for_that_person() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let server = MockServer::start().await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        repos
            .users
            .begin_local_deletion(user_id)
            .await
            .expect("marker");
        let error = repos
            .jobs
            .insert(
                &NewSyncJob {
                    id: Uuid::new_v4(),
                    device_id,
                    user_id,
                    enrollment_id: None,
                    operation: SET_USER.to_string(),
                    next_attempt_at: None,
                },
                Utc::now(),
            )
            .await
            .expect_err("marker rejects insert");
        assert!(matches!(error, SyncJobError::DeletionStarted));
        let statuses = repos
            .jobs
            .statuses_for(device_id, user_id, SET_USER)
            .await
            .expect("jobs");
        assert!(statuses.is_empty());
        repos
            .users
            .clear_deletion_started(user_id)
            .await
            .expect("clear");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn deletion_marker_rejects_a_job_for_someone_elses_enrollment() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let person_id = add_user(&db, &repos.users).await;
        let other_id = add_user(&db, &repos.users).await;
        let server = MockServer::start().await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        let credential = create_credential(
            &repos.credentials,
            &repos.users,
            &test_vault(),
            person_id,
            "pin",
            "482913",
        )
        .await
        .expect("credential");
        let enrollment = create_enrollment(
            &repos.enrollments,
            &repos.users,
            &repos.credentials,
            &repos.devices,
            person_id,
            credential.id,
            device_id,
        )
        .await
        .expect("enrollment");
        repos
            .users
            .begin_local_deletion(person_id)
            .await
            .expect("marker");
        let error = repos
            .jobs
            .insert(
                &NewSyncJob {
                    id: Uuid::new_v4(),
                    device_id,
                    user_id: other_id,
                    enrollment_id: Some(enrollment.id),
                    operation: SET_PIN.to_string(),
                    next_attempt_at: None,
                },
                Utc::now(),
            )
            .await
            .expect_err("cross-user enrollment is rejected");
        assert!(matches!(error, SyncJobError::DeletionStarted));
        repos
            .users
            .clear_deletion_started(person_id)
            .await
            .expect("clear");
        let mismatch = repos
            .jobs
            .insert(
                &NewSyncJob {
                    id: Uuid::new_v4(),
                    device_id,
                    user_id: other_id,
                    enrollment_id: Some(enrollment.id),
                    operation: SET_PIN.to_string(),
                    next_attempt_at: None,
                },
                Utc::now(),
            )
            .await
            .expect_err("enrollment must belong to the job user");
        assert!(matches!(mismatch, SyncJobError::Rejected));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn failed_job_retry_stops_while_the_deletion_marker_is_set() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let server = MockServer::start().await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        assign_user_device(
            &repos.users,
            &repos.devices,
            &repos.assignments,
            user_id,
            device_id,
        )
        .await
        .expect("assignment");
        put_job_in_status(&repos.jobs, device_id, user_id, STATUS_FAILED).await;
        sqlx::query("UPDATE users SET deletion_started_at = NOW() WHERE id = $1")
            .bind(user_id)
            .execute(&db.pool())
            .await
            .expect("marker");
        let failed = repos
            .jobs
            .find_by_device_and_status(device_id, STATUS_FAILED, 10)
            .await
            .expect("failed rows")
            .into_iter()
            .find(|row| row.user_id == user_id)
            .expect("failed job");
        let error = retry_sync_job(
            &repos.jobs,
            &repos.users,
            &repos.devices,
            &repos.assignments,
            &repos.device_users,
            &repos.enrollments,
            &repos.credentials,
            &test_vault(),
            failed.id,
            Utc::now(),
        )
        .await
        .expect_err("retry stops");
        assert_eq!(error, SyncRetryError::DeletionInProgress);
        let statuses = repos
            .jobs
            .statuses_for(device_id, user_id, SET_USER)
            .await
            .expect("jobs");
        assert_eq!(statuses, vec![STATUS_FAILED.to_string()]);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn existing_marker_is_removed_with_the_person_after_device_success() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let server = MockServer::start().await;
        mount_delete(&server, "Response-Code=0").await;
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        put_job_in_status(&repos.jobs, device_id, user_id, STATUS_SUCCEEDED).await;
        seed_deletion_marker(&db, user_id).await;
        let matrix = MatrixAdapter::new().expect("matrix");

        delete_person(&repos, &matrix, user_id)
            .await
            .expect("resumed delete");
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_none());
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_none());
        assert!(repos
            .device_users
            .list_for_user(user_id)
            .await
            .expect("mappings")
            .is_empty());
        let statuses = repos
            .jobs
            .statuses_for(device_id, user_id, SET_USER)
            .await
            .expect("jobs");
        assert!(statuses.is_empty());
        let requests = server.received_requests().await.expect("requests");
        assert!(delete_was_requested(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn existing_marker_is_cleared_when_device_deletion_fails() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let server = MockServer::start().await;
        mount_delete(&server, "Response-Code=24").await;
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        seed_deletion_marker(&db, user_id).await;
        let matrix = MatrixAdapter::new().expect("matrix");

        let error = delete_person(&repos, &matrix, user_id)
            .await
            .expect_err("device rejects delete");
        assert_eq!(error, UserError::ApiError { code: 24 });
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_some());
        assert!(repos
            .device_users
            .find_by_user_and_device(user_id, device_id)
            .await
            .expect("mapping")
            .is_some());
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_none());
        let requests = server.received_requests().await.expect("requests");
        assert!(delete_was_requested(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn existing_marker_with_a_blocking_job_makes_no_device_request() {
    run_isolated_test(|db| async move {
        let repos = repos(&db);
        let server = MockServer::start().await;
        mount_delete(&server, "Response-Code=0").await;
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, server.address().port()).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        put_job_in_status(&repos.jobs, device_id, user_id, STATUS_PENDING).await;
        seed_deletion_marker(&db, user_id).await;
        let matrix = MatrixAdapter::new().expect("matrix");

        let error = delete_person(&repos, &matrix, user_id)
            .await
            .expect_err("blocking job stops resumed delete");
        assert_eq!(error, UserError::HasSyncJobs);
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_some());
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_some());
        let requests = server.received_requests().await.expect("requests");
        assert!(requests.is_empty());
        assert_eq!(
            repos
                .users
                .matrix_operation_lease(user_id)
                .await
                .expect("lease"),
            MatrixOperationLeaseView::Idle { generation: 0 }
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_provision_lease_blocks_deletion_before_http() {
    let server = MockServer::start().await;
    mount_delete(&server, "Response-Code=0").await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, port).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        let now = Utc::now();
        let held = repos
            .users
            .acquire_matrix_operation(
                user_id,
                MatrixOperation::Provision,
                now,
                now + Duration::hours(1),
            )
            .await
            .expect("provision lease");
        let matrix = MatrixAdapter::new().expect("matrix");
        let error = delete_person(&repos, &matrix, user_id)
            .await
            .expect_err("provision lease blocks delete");
        assert_eq!(error, UserError::MatrixOperationBusy);
        assert!(!delete_was_requested(
            &server.received_requests().await.expect("requests")
        ));
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_some());
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_some());
        assert_eq!(
            repos
                .users
                .matrix_operation_lease(user_id)
                .await
                .expect("lease"),
            MatrixOperationLeaseView::Held(held)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_held_delete_lease_blocks_the_other_attempt_before_http() {
    let server = MockServer::start().await;
    mount_delete(&server, "Response-Code=0").await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let second = repos(&db);
        let user_id = add_user(&db, &second.users).await;
        let device_id = add_device(&db, &second.devices, port).await;
        ensure_mapping(
            &second.device_users,
            &second.users,
            &second.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        let arrived = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let first = repos(&db);
        let matrix = MatrixAdapter::new().expect("matrix");
        let first_matrix = matrix.clone();
        let first_arrived = Arc::clone(&arrived);
        let first_release = Arc::clone(&release);
        let owner = tokio::spawn(async move {
            delete_user_before_local_commit(
                &first.users,
                &first.devices,
                &first.device_users,
                &first.assignments,
                &first.credentials,
                &first.enrollments,
                &first.sessions,
                &first.jobs,
                &test_vault(),
                &first_matrix,
                user_id,
                async move {
                    first_arrived.wait().await;
                    first_release.wait().await;
                },
                std::future::ready(()),
            )
            .await
        });
        arrived.wait().await;
        assert!(!delete_was_requested(
            &server.received_requests().await.expect("requests")
        ));
        let error = delete_person(&second, &matrix, user_id)
            .await
            .expect_err("second delete waits for the lease");
        assert_eq!(error, UserError::MatrixOperationBusy);
        assert!(!delete_was_requested(
            &server.received_requests().await.expect("requests")
        ));
        match second
            .users
            .matrix_operation_lease(user_id)
            .await
            .expect("lease")
        {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Delete);
                assert_eq!(lease.generation, 1);
            }
            other => panic!("delete lease was released: {other:?}"),
        }
        release.wait().await;
        owner.await.expect("owner").expect("first delete");
        assert!(second
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_none());
        assert!(delete_was_requested(
            &server.received_requests().await.expect("requests")
        ));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn an_expired_lease_lets_deletion_acquire_the_next_generation() {
    let server = MockServer::start().await;
    mount_delete(&server, "Response-Code=0").await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, port).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        let now = Utc::now();
        repos
            .users
            .acquire_matrix_operation(
                user_id,
                MatrixOperation::Provision,
                now,
                now + Duration::hours(1),
            )
            .await
            .expect("expired provision");
        expire_lease(&db, user_id).await;
        let matrix = MatrixAdapter::new().expect("matrix");
        delete_user_before_local_commit(
            &repos.users,
            &repos.devices,
            &repos.device_users,
            &repos.assignments,
            &repos.credentials,
            &repos.enrollments,
            &repos.sessions,
            &repos.jobs,
            &test_vault(),
            &matrix,
            user_id,
            async {
                match repos
                    .users
                    .matrix_operation_lease(user_id)
                    .await
                    .expect("lease")
                {
                    MatrixOperationLeaseView::Held(lease) => {
                        assert_eq!(lease.operation, MatrixOperation::Delete);
                        assert_eq!(lease.generation, 2);
                    }
                    other => panic!("expired lease was not replaced: {other:?}"),
                }
                assert!(!delete_was_requested(
                    &server.received_requests().await.expect("requests")
                ));
            },
            std::future::ready(()),
        )
        .await
        .expect("delete");
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_resumed_deletion_acquires_a_delete_lease_after_expiry() {
    let server = MockServer::start().await;
    mount_delete(&server, "Response-Code=0").await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, port).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        seed_deletion_marker(&db, user_id).await;
        let now = Utc::now();
        repos
            .users
            .acquire_matrix_operation(
                user_id,
                MatrixOperation::Delete,
                now,
                now + Duration::hours(1),
            )
            .await
            .expect("old delete lease");
        expire_lease(&db, user_id).await;
        let matrix = MatrixAdapter::new().expect("matrix");
        delete_user_before_local_commit(
            &repos.users,
            &repos.devices,
            &repos.device_users,
            &repos.assignments,
            &repos.credentials,
            &repos.enrollments,
            &repos.sessions,
            &repos.jobs,
            &test_vault(),
            &matrix,
            user_id,
            async {
                match repos
                    .users
                    .matrix_operation_lease(user_id)
                    .await
                    .expect("lease")
                {
                    MatrixOperationLeaseView::Held(lease) => {
                        assert_eq!(lease.operation, MatrixOperation::Delete);
                        assert_eq!(lease.generation, 2);
                    }
                    other => panic!("resumed delete did not acquire: {other:?}"),
                }
                assert!(repos
                    .users
                    .deletion_started_at(user_id)
                    .await
                    .expect("marker")
                    .is_some());
            },
            std::future::ready(()),
        )
        .await
        .expect("resumed delete");
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_none());
        assert!(delete_was_requested(
            &server.received_requests().await.expect("requests")
        ));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_stale_delete_generation_cannot_release_or_remove_local_rows() {
    let server = MockServer::start().await;
    mount_delete(&server, "Response-Code=0").await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, port).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        let matrix = MatrixAdapter::new().expect("matrix");
        let error = delete_user_before_local_commit(
            &repos.users,
            &repos.devices,
            &repos.device_users,
            &repos.assignments,
            &repos.credentials,
            &repos.enrollments,
            &repos.sessions,
            &repos.jobs,
            &test_vault(),
            &matrix,
            user_id,
            std::future::ready(()),
            async {
                let newer = Utc::now() + Duration::hours(3);
                sqlx::query(
                    r#"
                    UPDATE users
                    SET matrix_operation_generation = matrix_operation_generation + 1,
                        matrix_operation_until = $2
                    WHERE id = $1
                    "#,
                )
                .bind(user_id)
                .bind(newer)
                .execute(&db.pool())
                .await
                .expect("replace lease");
            },
        )
        .await
        .expect_err("stale delete");
        assert_eq!(error, UserError::MatrixOperationStale);
        assert!(delete_was_requested(
            &server.received_requests().await.expect("requests")
        ));
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_some());
        assert!(repos
            .device_users
            .find_by_user_and_device(user_id, device_id)
            .await
            .expect("mapping")
            .is_some());
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_some());
        match repos
            .users
            .matrix_operation_lease(user_id)
            .await
            .expect("lease")
        {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Delete);
                assert_eq!(lease.generation, 2);
                assert!(lease.until > Utc::now() + Duration::hours(2));
            }
            other => panic!("newer lease was released: {other:?}"),
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_worker_holding_the_provision_lease_is_not_overlapped_by_deletion() {
    let server = MockServer::start().await;
    mount_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, port).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        put_job_in_status(&repos.jobs, device_id, user_id, STATUS_PENDING).await;
        let gate = DeviceCallGate::new();
        let matrix = MatrixAdapter::new().expect("matrix");
        let ctx = SyncContext {
            jobs: repos.jobs.clone(),
            users: repos.users.clone(),
            devices: repos.devices.clone(),
            device_users: repos.device_users.clone(),
            credentials: repos.credentials.clone(),
            enrollments: repos.enrollments.clone(),
            vault: Arc::new(test_vault()),
            matrix: matrix.clone(),
            gate: DeviceEnrollmentGate::new(),
            config: SyncWorkerConfig::try_new(std::time::Duration::from_secs(30)).expect("lease"),
            only_devices: Some(vec![device_id]),
            device_call_gate: Some(gate.clone()),
        };
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let worker = tokio::spawn(async move { run_once(&running, &rx).await });
        gate.arrive_before().await;
        gate.release_before().await;
        gate.arrive_locked().await;
        gate.release_locked().await;
        gate.arrive_committed().await;
        match repos
            .users
            .matrix_operation_lease(user_id)
            .await
            .expect("lease")
        {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Provision);
            }
            other => panic!("worker did not hold the provision lease: {other:?}"),
        }
        let error = delete_person(&repos, &matrix, user_id)
            .await
            .expect_err("deletion overlaps the worker");
        assert_eq!(error, UserError::HasSyncJobs);
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_none());
        assert!(!delete_was_requested(
            &server.received_requests().await.expect("requests")
        ));
        gate.release_committed().await;
        gate.arrive_finished().await;
        gate.release_finished().await;
        worker.await.expect("worker");
        drop(shutdown);
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_some());
        assert!(!delete_was_requested(
            &server.received_requests().await.expect("requests")
        ));
        assert_eq!(
            repos
                .users
                .matrix_operation_lease(user_id)
                .await
                .expect("lease"),
            MatrixOperationLeaseView::Idle { generation: 1 }
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_delete_lease_returns_the_worker_claim_without_http() {
    let server = MockServer::start().await;
    mount_delete(&server, "Response-Code=0").await;
    mount_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, port).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        let arrived = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let owner_pool = db.pool();
        let owner_repos = Repos {
            users: UserRepository::new(owner_pool.clone()),
            devices: DeviceRepository::new(owner_pool.clone()),
            device_users: DeviceUserRepository::new(owner_pool.clone()),
            assignments: UserDeviceRepository::new(owner_pool.clone()),
            credentials: CredentialRepository::new(owner_pool.clone()),
            enrollments: EnrollmentRepository::new(owner_pool.clone()),
            sessions: EnrollmentSessionRepository::new(owner_pool.clone()),
            jobs: SyncJobRepository::new(owner_pool),
        };
        let owner_matrix = MatrixAdapter::new().expect("matrix");
        let owner_arrived = Arc::clone(&arrived);
        let owner_release = Arc::clone(&release);
        let owner = tokio::spawn(async move {
            delete_user_before_local_commit(
                &owner_repos.users,
                &owner_repos.devices,
                &owner_repos.device_users,
                &owner_repos.assignments,
                &owner_repos.credentials,
                &owner_repos.enrollments,
                &owner_repos.sessions,
                &owner_repos.jobs,
                &test_vault(),
                &owner_matrix,
                user_id,
                async move {
                    owner_arrived.wait().await;
                    owner_release.wait().await;
                },
                std::future::ready(()),
            )
            .await
        });
        arrived.wait().await;
        let refused = repos
            .jobs
            .insert(
                &NewSyncJob {
                    id: Uuid::new_v4(),
                    device_id,
                    user_id,
                    enrollment_id: None,
                    operation: SET_USER.to_string(),
                    next_attempt_at: None,
                },
                Utc::now(),
            )
            .await
            .expect_err("marker refuses a new job");
        assert!(matches!(refused, SyncJobError::DeletionStarted));
        let matrix = MatrixAdapter::new().expect("matrix");
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &SyncContext {
                jobs: repos.jobs.clone(),
                users: repos.users.clone(),
                devices: repos.devices.clone(),
                device_users: repos.device_users.clone(),
                credentials: repos.credentials.clone(),
                enrollments: repos.enrollments.clone(),
                vault: Arc::new(test_vault()),
                matrix: matrix.clone(),
                gate: DeviceEnrollmentGate::new(),
                config: SyncWorkerConfig::try_new(std::time::Duration::from_secs(30))
                    .expect("lease"),
                only_devices: Some(vec![device_id]),
                device_call_gate: None,
            },
            &rx,
        )
        .await;
        drop(shutdown);
        assert!(repos
            .jobs
            .find_for_device_users(device_id, &[user_id])
            .await
            .expect("jobs")
            .is_empty());
        let requests = server.received_requests().await.expect("requests");
        assert!(!delete_was_requested(&requests));
        assert!(!requests.iter().any(|request| {
            request
                .url
                .query()
                .is_some_and(|query| query.contains("action=set"))
        }));
        match repos
            .users
            .matrix_operation_lease(user_id)
            .await
            .expect("lease")
        {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Delete);
                assert_eq!(lease.generation, 1);
            }
            other => panic!("delete lease was cleared: {other:?}"),
        }
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_some());
        release.wait().await;
        owner.await.expect("owner").expect("delete");
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_none());
        let finished = server.received_requests().await.expect("requests");
        assert!(delete_was_requested(&finished));
        assert!(!finished.iter().any(|request| {
            request
                .url
                .query()
                .is_some_and(|query| query.contains("action=set"))
        }));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn an_in_flight_delete_cannot_commit_after_a_newer_generation() {
    let server = MockServer::start().await;
    mount_delete(&server, "Response-Code=0").await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let device_id = add_device(&db, &repos.devices, port).await;
        ensure_mapping(
            &repos.device_users,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        let matrix = MatrixAdapter::new().expect("matrix");
        let error = delete_user_before_local_commit(
            &repos.users,
            &repos.devices,
            &repos.device_users,
            &repos.assignments,
            &repos.credentials,
            &repos.enrollments,
            &repos.sessions,
            &repos.jobs,
            &test_vault(),
            &matrix,
            user_id,
            async {
                expire_lease(&db, user_id).await;
                let now = Utc::now();
                let refused = repos
                    .users
                    .acquire_matrix_operation(
                        user_id,
                        MatrixOperation::Provision,
                        now,
                        now + Duration::hours(1),
                    )
                    .await
                    .expect_err("marker refuses provision");
                assert!(matches!(
                    refused,
                    MatrixOperationLeaseError::DeletionStarted
                ));
                let replacement = repos
                    .users
                    .acquire_matrix_operation(
                        user_id,
                        MatrixOperation::Delete,
                        now,
                        now + Duration::hours(1),
                    )
                    .await
                    .expect("replacement");
                assert_eq!(replacement.generation, 2);
                assert_eq!(replacement.operation, MatrixOperation::Delete);
                assert!(!delete_was_requested(
                    &server.received_requests().await.expect("requests")
                ));
            },
            std::future::ready(()),
        )
        .await
        .expect_err("stale delete");
        assert_eq!(error, UserError::MatrixOperationStale);
        assert!(delete_was_requested(
            &server.received_requests().await.expect("requests")
        ));
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_some());
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_some());
        match repos
            .users
            .matrix_operation_lease(user_id)
            .await
            .expect("lease")
        {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Delete);
                assert_eq!(lease.generation, 2);
            }
            other => panic!("replacement lease was released: {other:?}"),
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_replaced_delete_lease_sends_no_later_device_request() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_delete(&first, "Response-Code=0").await;
    mount_delete(&second, "Response-Code=0").await;
    run_isolated_test(move |db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let first_device = add_device(&db, &repos.devices, first.address().port()).await;
        let second_device = add_device(&db, &repos.devices, second.address().port()).await;
        for device_id in [first_device, second_device] {
            ensure_mapping(
                &repos.device_users,
                &repos.users,
                &repos.devices,
                user_id,
                device_id,
            )
            .await
            .expect("mapping");
        }
        stamp_mapping_order(&db, user_id, first_device, second_device).await;
        let matrix = MatrixAdapter::new().expect("matrix");
        let error = delete_user_before_next_device(
            &repos.users,
            &repos.devices,
            &repos.device_users,
            &repos.assignments,
            &repos.credentials,
            &repos.enrollments,
            &repos.sessions,
            &repos.jobs,
            &test_vault(),
            &matrix,
            user_id,
            std::future::ready(()),
            std::future::ready(()),
            async {
                expire_lease(&db, user_id).await;
                let now = Utc::now();
                let replacement = repos
                    .users
                    .acquire_matrix_operation(
                        user_id,
                        MatrixOperation::Delete,
                        now,
                        now + Duration::hours(1),
                    )
                    .await
                    .expect("replacement");
                assert_eq!(replacement.generation, 2);
            },
            false,
        )
        .await
        .expect_err("stale continuation");
        assert_eq!(error, UserError::MatrixOperationStale);
        assert!(delete_was_requested(
            &first.received_requests().await.expect("first")
        ));
        assert!(!delete_was_requested(
            &second.received_requests().await.expect("second")
        ));
        assert!(repos
            .users
            .find_by_id(user_id)
            .await
            .expect("user")
            .is_some());
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_some());
        match repos
            .users
            .matrix_operation_lease(user_id)
            .await
            .expect("lease")
        {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Delete);
                assert_eq!(lease.generation, 2);
            }
            other => panic!("newer delete lease was released: {other:?}"),
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_failed_delete_renewal_sends_no_later_request_or_clears_the_lease() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_delete(&first, "Response-Code=0").await;
    mount_delete(&second, "Response-Code=0").await;
    run_isolated_test(move |db| async move {
        let repos = repos(&db);
        let user_id = add_user(&db, &repos.users).await;
        let first_device = add_device(&db, &repos.devices, first.address().port()).await;
        let second_device = add_device(&db, &repos.devices, second.address().port()).await;
        for device_id in [first_device, second_device] {
            ensure_mapping(
                &repos.device_users,
                &repos.users,
                &repos.devices,
                user_id,
                device_id,
            )
            .await
            .expect("mapping");
        }
        stamp_mapping_order(&db, user_id, first_device, second_device).await;
        let matrix = MatrixAdapter::new().expect("matrix");
        let error = delete_user_before_next_device(
            &repos.users,
            &repos.devices,
            &repos.device_users,
            &repos.assignments,
            &repos.credentials,
            &repos.enrollments,
            &repos.sessions,
            &repos.jobs,
            &test_vault(),
            &matrix,
            user_id,
            std::future::ready(()),
            std::future::ready(()),
            std::future::ready(()),
            true,
        )
        .await
        .expect_err("renewal failure");
        assert_eq!(error, UserError::Unavailable);
        assert!(delete_was_requested(
            &first.received_requests().await.expect("first")
        ));
        assert!(!delete_was_requested(
            &second.received_requests().await.expect("second")
        ));
        assert!(repos
            .users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_some());
        match repos
            .users
            .matrix_operation_lease(user_id)
            .await
            .expect("lease")
        {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Delete);
                assert_eq!(lease.generation, 1);
            }
            other => panic!("renewal failure changed the lease: {other:?}"),
        }
    })
    .await;
}

async fn expire_lease(db: &IsolatedDatabase, user_id: Uuid) {
    sqlx::query(
        "UPDATE users SET matrix_operation_until = NOW() - INTERVAL '1 minute' WHERE id = $1",
    )
    .bind(user_id)
    .execute(&db.pool())
    .await
    .expect("expire lease");
}

async fn mount_set(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .and(query_param("action", "set"))
        .and(basic_auth("admin", PASSWORD))
        .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .respond_with(
            ResponseTemplate::new(401).insert_header("WWW-Authenticate", "Basic realm=\"device\""),
        )
        .with_priority(2)
        .mount(server)
        .await;
}
