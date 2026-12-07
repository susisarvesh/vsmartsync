//! Capture must not send a second `users?action=set` beside the sync worker.
//!
//! Ignored by default so `cargo test` stays offline. The HTTP stand-in is
//! local. These tests do not talk to a physical COSEC device.

use std::sync::Arc;

use chrono::{Duration, Utc};
use uuid::Uuid;

use crate::database::models::{
    CredentialWriteRecord, EnrollmentSessionWriteRecord, EnrollmentWriteRecord,
};
use crate::database::repositories::{
    DeviceRepository, DeviceUserRepository, EnrollmentSessionRepository, MatrixOperation,
    MatrixOperationLeaseError, MatrixOperationLeaseView, NewSyncJob, SyncJobRepository,
    UserRepository, SET_PIN, SET_USER, STATUS_CLAIMED, STATUS_FAILED, STATUS_PENDING, STATUS_RETRY,
    STATUS_SUCCEEDED,
};
use crate::database::{run_isolated_test, IsolatedDatabase};
use crate::domains::device_users::{ensure_mapping, mark_provisioned};
use crate::domains::devices::create_device;
use crate::domains::enrollments::DeviceEnrollmentGate;
use crate::domains::synchronization::{
    run_once, shutdown_channel, DeviceCallGate, SyncContext, SyncWorkerConfig,
};
use crate::domains::users::create_user;
use crate::matrix::{HardwareEnrollType, MatrixAdapter};
use crate::SecretVault;
use wiremock::matchers::{basic_auth, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::hardware::{run_capture, CaptureLeaseGate};
use super::EnrollmentError;

const PASSWORD: &str = "secret";

fn test_vault() -> SecretVault {
    SecretVault::from_key([91u8; 32]).expect("vault")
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

async fn put_job_in_status(
    jobs: &SyncJobRepository,
    device_id: Uuid,
    user_id: Uuid,
    operation: &str,
    status: &str,
) {
    let now = Utc::now();
    let inserted = jobs
        .insert(
            &NewSyncJob {
                id: Uuid::new_v4(),
                device_id,
                user_id,
                enrollment_id: None,
                operation: operation.to_string(),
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

fn sent_user_set(requests: &[wiremock::Request]) -> bool {
    requests.iter().any(|request| {
        request.url.path() == "/device.cgi/users"
            && request
                .url
                .query()
                .is_some_and(|query| query.contains("action=set"))
    })
}

async fn capture(
    db: &IsolatedDatabase,
    matrix: &MatrixAdapter,
    user_id: Uuid,
    device_id: Uuid,
) -> Result<(), EnrollmentError> {
    let pool = db.pool();
    run_capture(
        &EnrollmentSessionRepository::new(pool.clone()),
        &UserRepository::new(pool.clone()),
        &DeviceRepository::new(pool.clone()),
        &DeviceUserRepository::new(pool.clone()),
        &SyncJobRepository::new(pool),
        &test_vault(),
        matrix,
        Uuid::new_v4(),
        user_id,
        device_id,
        HardwareEnrollType::Biometric,
        None,
    )
    .await
    .map(|_| ())
}

async fn mount_user_set(server: &MockServer) {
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

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn provisioned_mapping_does_not_send_initial_set() {
    run_isolated_test(|db| async move {
        let server = MockServer::start().await;
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, server.address().port()).await;
        let mapping = ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        mark_provisioned(&device_users, mapping.id)
            .await
            .expect("provisioned");

        let error = capture(
            &db,
            &MatrixAdapter::new().expect("matrix"),
            user_id,
            device_id,
        )
        .await
        .expect_err("later read is not mocked");
        assert_ne!(error, EnrollmentError::SyncJob);
        let requests = server.received_requests().await.expect("requests");
        assert!(!sent_user_set(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn every_set_user_status_suppresses_the_initial_set() {
    run_isolated_test(|db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let jobs = SyncJobRepository::new(db.pool());
        let matrix = MatrixAdapter::new().expect("matrix");
        let mut servers = Vec::new();
        for status in [
            STATUS_PENDING,
            STATUS_CLAIMED,
            STATUS_RETRY,
            STATUS_FAILED,
            STATUS_SUCCEEDED,
        ] {
            let server = MockServer::start().await;
            let user_id = add_user(&db, &users).await;
            let device_id = add_device(&db, &devices, server.address().port()).await;
            ensure_mapping(&device_users, &users, &devices, user_id, device_id)
                .await
                .expect("mapping");
            put_job_in_status(&jobs, device_id, user_id, SET_USER, status).await;

            let error = capture(&db, &matrix, user_id, device_id)
                .await
                .expect_err("job blocks capture");
            assert_eq!(error, EnrollmentError::SyncJob, "{status}");
            let requests = server.received_requests().await.expect("requests");
            assert!(requests.is_empty(), "{status} sent a device request");
            assert_eq!(
                users.matrix_operation_lease(user_id).await.expect("lease"),
                MatrixOperationLeaseView::Idle { generation: 0 }
            );
            servers.push(server);
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn active_job_blocks_even_when_the_mapping_is_provisioned() {
    run_isolated_test(|db| async move {
        let server = MockServer::start().await;
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let jobs = SyncJobRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, server.address().port()).await;
        let mapping = ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        mark_provisioned(&device_users, mapping.id)
            .await
            .expect("provisioned");
        put_job_in_status(&jobs, device_id, user_id, SET_USER, STATUS_PENDING).await;

        let error = capture(
            &db,
            &MatrixAdapter::new().expect("matrix"),
            user_id,
            device_id,
        )
        .await
        .expect_err("pending job still writes");
        assert_eq!(error, EnrollmentError::SyncJob);
        let requests = server.received_requests().await.expect("requests");
        assert!(requests.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn succeeded_job_does_not_block_a_provisioned_mapping() {
    run_isolated_test(|db| async move {
        let server = MockServer::start().await;
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let jobs = SyncJobRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, server.address().port()).await;
        let mapping = ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        mark_provisioned(&device_users, mapping.id)
            .await
            .expect("provisioned");
        put_job_in_status(&jobs, device_id, user_id, SET_USER, STATUS_SUCCEEDED).await;

        let error = capture(
            &db,
            &MatrixAdapter::new().expect("matrix"),
            user_id,
            device_id,
        )
        .await
        .expect_err("later read is not mocked");
        assert_ne!(error, EnrollmentError::SyncJob);
        let requests = server.received_requests().await.expect("requests");
        assert!(!requests.is_empty());
        assert!(!sent_user_set(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn missing_mapping_and_set_pin_job_still_send_set_user() {
    run_isolated_test(|db| async move {
        let server = MockServer::start().await;
        mount_user_set(&server).await;
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let jobs = SyncJobRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, server.address().port()).await;
        put_job_in_status(&jobs, device_id, user_id, SET_PIN, STATUS_PENDING).await;

        let error = capture(
            &db,
            &MatrixAdapter::new().expect("matrix"),
            user_id,
            device_id,
        )
        .await
        .expect_err("count read is not mocked");
        assert_ne!(error, EnrollmentError::SyncJob);
        let requests = server.received_requests().await.expect("requests");
        assert!(sent_user_set(&requests));
        let stored = jobs
            .statuses_for(device_id, user_id, SET_USER)
            .await
            .expect("jobs");
        assert!(stored.is_empty());
        let pin_jobs = jobs
            .statuses_for(device_id, user_id, SET_PIN)
            .await
            .expect("pin job");
        assert_eq!(pin_jobs, vec![STATUS_PENDING.to_string()]);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_delete_lease_or_deletion_marker_sends_no_capture_request() {
    let server = MockServer::start().await;
    mount_user_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let matrix = MatrixAdapter::new().expect("matrix");
        let marked = add_user(&db, &users).await;
        let marked_device = add_device(&db, &devices, port).await;
        ensure_mapping(&device_users, &users, &devices, marked, marked_device)
            .await
            .expect("mapping");
        sqlx::query("UPDATE users SET deletion_started_at = NOW() WHERE id = $1")
            .bind(marked)
            .execute(&db.pool())
            .await
            .expect("marker");
        let error = capture(&db, &matrix, marked, marked_device)
            .await
            .expect_err("marker");
        assert_eq!(error, EnrollmentError::DeletionInProgress);
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());

        let held_user = add_user(&db, &users).await;
        let now = Utc::now();
        let held = users
            .acquire_matrix_operation(
                held_user,
                MatrixOperation::Delete,
                now,
                now + Duration::hours(1),
            )
            .await
            .expect("delete lease");
        let error = capture(&db, &matrix, held_user, marked_device)
            .await
            .expect_err("delete lease");
        assert_eq!(error, EnrollmentError::MatrixOperationBusy);
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
        assert_eq!(
            users
                .matrix_operation_lease(held_user)
                .await
                .expect("lease"),
            MatrixOperationLeaseView::Held(held)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn capture_holds_the_provision_lease_from_before_http_until_failure() {
    let server = MockServer::start().await;
    mount_user_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        let gate = CaptureLeaseGate::new();
        let matrix = MatrixAdapter::new().expect("matrix");
        let running = gate.clone();
        let pool = db.pool();
        let task = tokio::spawn(async move {
            run_capture(
                &EnrollmentSessionRepository::new(pool.clone()),
                &UserRepository::new(pool.clone()),
                &DeviceRepository::new(pool.clone()),
                &DeviceUserRepository::new(pool.clone()),
                &SyncJobRepository::new(pool),
                &test_vault(),
                &matrix,
                Uuid::new_v4(),
                user_id,
                device_id,
                HardwareEnrollType::Biometric,
                Some(running),
            )
            .await
        });
        gate.arrive_acquired().await;
        match users.matrix_operation_lease(user_id).await.expect("lease") {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Provision);
            }
            other => panic!("lease was not acquired before HTTP: {other:?}"),
        }
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
        gate.release_acquired().await;
        gate.arrive_before_provision().await;
        assert!(sent_user_set(
            &server.received_requests().await.expect("requests")
        ));
        gate.release_before_provision().await;
        gate.arrive_after_first_write().await;
        match users.matrix_operation_lease(user_id).await.expect("lease") {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Provision);
                assert_eq!(lease.generation, 1);
            }
            other => panic!("lease was released before the capture sequence: {other:?}"),
        }
        let mapping = device_users
            .find_by_user_and_device(user_id, device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_some());
        assert!(!sent_enroll(
            &server.received_requests().await.expect("requests")
        ));
        gate.release_after_first_write().await;
        gate.arrive_before_release().await;
        gate.release_before_release().await;
        let error = match task.await.expect("capture") {
            Err(error) => error,
            Ok(_) => panic!("later read"),
        };
        assert_ne!(error, EnrollmentError::MatrixOperationBusy);
        assert_eq!(
            users
                .matrix_operation_lease(user_id)
                .await
                .expect("released"),
            MatrixOperationLeaseView::Idle { generation: 1 }
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_replaced_generation_does_not_provision_or_release_the_new_lease() {
    let server = MockServer::start().await;
    mount_user_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        let gate = CaptureLeaseGate::new();
        let matrix = MatrixAdapter::new().expect("matrix");
        let running = gate.clone();
        let pool = db.pool();
        let task = tokio::spawn(async move {
            run_capture(
                &EnrollmentSessionRepository::new(pool.clone()),
                &UserRepository::new(pool.clone()),
                &DeviceRepository::new(pool.clone()),
                &DeviceUserRepository::new(pool.clone()),
                &SyncJobRepository::new(pool),
                &test_vault(),
                &matrix,
                Uuid::new_v4(),
                user_id,
                device_id,
                HardwareEnrollType::Biometric,
                Some(running),
            )
            .await
        });
        gate.arrive_acquired().await;
        gate.release_acquired().await;
        gate.arrive_before_provision().await;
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
        gate.release_before_provision().await;
        let error = match task.await.expect("capture") {
            Err(error) => error,
            Ok(_) => panic!("stale"),
        };
        assert_eq!(error, EnrollmentError::MatrixOperationStale);
        let mapping = device_users
            .find_by_user_and_device(user_id, device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_none());
        assert!(!sent_enroll(
            &server.received_requests().await.expect("requests")
        ));
        match users.matrix_operation_lease(user_id).await.expect("lease") {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Provision);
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
async fn a_failed_provision_check_does_not_write_or_release() {
    let server = MockServer::start().await;
    mount_user_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        let gate = CaptureLeaseGate::new();
        gate.fail_validation();
        let matrix = MatrixAdapter::new().expect("matrix");
        let running = gate.clone();
        let pool = db.pool();
        let task = tokio::spawn(async move {
            run_capture(
                &EnrollmentSessionRepository::new(pool.clone()),
                &UserRepository::new(pool.clone()),
                &DeviceRepository::new(pool.clone()),
                &DeviceUserRepository::new(pool.clone()),
                &SyncJobRepository::new(pool),
                &test_vault(),
                &matrix,
                Uuid::new_v4(),
                user_id,
                device_id,
                HardwareEnrollType::Biometric,
                Some(running),
            )
            .await
        });
        gate.arrive_acquired().await;
        let held = users.matrix_operation_lease(user_id).await.expect("lease");
        gate.release_acquired().await;
        gate.arrive_before_provision().await;
        gate.release_before_provision().await;
        let error = match task.await.expect("capture") {
            Err(error) => error,
            Ok(_) => panic!("validation"),
        };
        assert_eq!(error, EnrollmentError::Unavailable);
        let mapping = device_users
            .find_by_user_and_device(user_id, device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_none());
        assert!(!sent_enroll(
            &server.received_requests().await.expect("requests")
        ));
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("lease"),
            held
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_replaced_generation_does_not_commit_capture_success() {
    run_isolated_test(|db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let sessions = EnrollmentSessionRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, 1).await;
        let now = Utc::now();
        let session_id = Uuid::new_v4();
        sessions
            .insert(&EnrollmentSessionWriteRecord {
                id: session_id,
                user_id,
                device_id,
                enroll_type: "biometric".to_string(),
                status: "saving".to_string(),
                started_at: now,
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("session");
        let lease = users
            .acquire_matrix_operation(
                user_id,
                MatrixOperation::Provision,
                now,
                now + Duration::hours(1),
            )
            .await
            .expect("lease");
        sqlx::query(
            "UPDATE users SET matrix_operation_generation = matrix_operation_generation + 1 WHERE id = $1",
        )
        .bind(user_id)
        .execute(&db.pool())
        .await
        .expect("replace");
        let credential_id = Uuid::new_v4();
        let enrollment_id = Uuid::new_v4();
        let error = sessions
            .finish_capture_for_provision_lease(
                user_id,
                lease.generation,
                session_id,
                &CredentialWriteRecord {
                    id: credential_id,
                    user_id,
                    credential_type: "fingerprint".to_string(),
                    value_ciphertext: vec![1],
                    value_digest: vec![2],
                    display_hint: None,
                    card_type: None,
                    identifier_type: None,
                    status: "active".to_string(),
                    created_at: now,
                    updated_at: now,
                },
                &EnrollmentWriteRecord {
                    id: enrollment_id,
                    user_id,
                    credential_id,
                    device_id,
                    status: "active".to_string(),
                    cancelled_at: None,
                    revoked_at: None,
                    activated_at: Some(now),
                    identifier_digest: None,
                    created_at: now,
                    updated_at: now,
                },
                None,
                None,
                false,
                now,
                None,
            )
            .await
            .expect_err("stale save");
        assert!(matches!(error, MatrixOperationLeaseError::Stale));
        let session = sessions.find_by_id(session_id).await.expect("session").expect("row");
        assert_eq!(session.status, "saving");
        assert!(session.credential_id.is_none());
        match users.matrix_operation_lease(user_id).await.expect("lease") {
            MatrixOperationLeaseView::Held(current) => assert_eq!(current.generation, 2),
            other => panic!("lease changed: {other:?}"),
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_worker_provision_lease_is_not_overlapped_by_capture() {
    let server = MockServer::start().await;
    mount_user_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let jobs = SyncJobRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        put_job_in_status(&jobs, device_id, user_id, SET_USER, STATUS_PENDING).await;
        let gate = DeviceCallGate::new();
        let matrix = MatrixAdapter::new().expect("matrix");
        let ctx = SyncContext {
            jobs: jobs.clone(),
            users: users.clone(),
            devices: devices.clone(),
            device_users: device_users.clone(),
            credentials: crate::database::repositories::CredentialRepository::new(db.pool()),
            enrollments: crate::database::repositories::EnrollmentRepository::new(db.pool()),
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
        let held = users.matrix_operation_lease(user_id).await.expect("lease");
        let error = capture(&db, &matrix, user_id, device_id)
            .await
            .expect_err("capture overlaps the worker");
        assert_eq!(error, EnrollmentError::SyncJob);
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("lease"),
            held
        );
        gate.release_committed().await;
        gate.arrive_finished().await;
        gate.release_finished().await;
        worker.await.expect("worker");
        drop(shutdown);
        let requests = server.received_requests().await.expect("requests");
        assert_eq!(user_set_count(&requests), 1);
        assert!(!sent_enroll(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_worker_pin_lease_blocks_capture_without_another_set() {
    let server = MockServer::start().await;
    mount_pin_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let credentials = crate::database::repositories::CredentialRepository::new(db.pool());
        let enrollments = crate::database::repositories::EnrollmentRepository::new(db.pool());
        let jobs = SyncJobRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        let mapping = ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        mark_provisioned(&device_users, mapping.id)
            .await
            .expect("provisioned");
        let credential = crate::domains::credentials::create_credential(
            &credentials,
            &users,
            &test_vault(),
            user_id,
            "pin",
            "91827364",
        )
        .await
        .expect("pin");
        let enrollment = super::create_enrollment(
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
        put_job_in_status(&jobs, device_id, user_id, SET_PIN, STATUS_PENDING).await;
        let pinned = jobs
            .find_for_device_users(device_id, &[user_id])
            .await
            .expect("jobs")
            .into_iter()
            .find(|job| job.operation == SET_PIN)
            .expect("pin job");
        sqlx::query("UPDATE sync_jobs SET enrollment_id = $2 WHERE id = $1")
            .bind(pinned.id)
            .bind(enrollment.id)
            .execute(&db.pool())
            .await
            .expect("enrollment");
        let gate = DeviceCallGate::new();
        let matrix = MatrixAdapter::new().expect("matrix");
        let ctx = SyncContext {
            jobs: jobs.clone(),
            users: users.clone(),
            devices: devices.clone(),
            device_users: device_users.clone(),
            credentials: credentials.clone(),
            enrollments: enrollments.clone(),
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
        let held = users.matrix_operation_lease(user_id).await.expect("lease");
        let error = capture(&db, &matrix, user_id, device_id)
            .await
            .expect_err("capture overlaps the pin lease");
        assert_eq!(error, EnrollmentError::MatrixOperationBusy);
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("lease"),
            held
        );
        gate.release_committed().await;
        gate.arrive_finished().await;
        gate.release_finished().await;
        worker.await.expect("worker");
        drop(shutdown);
        let requests = server.received_requests().await.expect("requests");
        assert_eq!(user_set_count(&requests), 1);
        assert!(requests.iter().any(|request| {
            request
                .url
                .query()
                .is_some_and(|query| query.contains("user-pin="))
        }));
        assert!(!sent_enroll(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_capture_lease_blocks_deletion_before_http() {
    let server = MockServer::start().await;
    mount_rejected_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        let gate = CaptureLeaseGate::new();
        let matrix = MatrixAdapter::new().expect("matrix");
        let pool = db.pool();
        let capture_users = users.clone();
        let capture_devices = devices.clone();
        let capture_device_users = device_users.clone();
        let capture_gate = gate.clone();
        let capture_matrix = matrix.clone();
        let running = tokio::spawn(async move {
            run_capture(
                &EnrollmentSessionRepository::new(pool.clone()),
                &capture_users,
                &capture_devices,
                &capture_device_users,
                &SyncJobRepository::new(pool),
                &test_vault(),
                &capture_matrix,
                Uuid::new_v4(),
                user_id,
                device_id,
                HardwareEnrollType::Biometric,
                Some(capture_gate),
            )
            .await
        });
        gate.arrive_acquired().await;
        let held = users.matrix_operation_lease(user_id).await.expect("lease");
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
        let error = crate::domains::users::delete_user(
            &users,
            &devices,
            &device_users,
            &crate::database::repositories::UserDeviceRepository::new(db.pool()),
            &crate::database::repositories::CredentialRepository::new(db.pool()),
            &crate::database::repositories::EnrollmentRepository::new(db.pool()),
            &EnrollmentSessionRepository::new(db.pool()),
            &SyncJobRepository::new(db.pool()),
            &test_vault(),
            &matrix,
            user_id,
        )
        .await
        .expect_err("deletion overlaps capture");
        assert_eq!(error, crate::domains::users::UserError::MatrixOperationBusy);
        assert!(users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_some());
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("lease"),
            held
        );
        assert!(!server
            .received_requests()
            .await
            .expect("requests")
            .iter()
            .any(|request| {
                request
                    .url
                    .query()
                    .is_some_and(|query| query.contains("action=delete"))
            }));
        gate.release_acquired().await;
        gate.arrive_before_release().await;
        gate.release_before_release().await;
        let error = match running.await.expect("capture") {
            Err(error) => error,
            Ok(_) => panic!("capture continued"),
        };
        assert!(matches!(error, EnrollmentError::ApiError { code: 24 }));
        let requests = server.received_requests().await.expect("requests");
        assert!(sent_user_set(&requests));
        assert!(!requests.iter().any(|request| {
            request
                .url
                .query()
                .is_some_and(|query| query.contains("action=delete"))
        }));
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("lease"),
            MatrixOperationLeaseView::Idle { generation: 1 }
        );
        assert!(users
            .deletion_started_at(user_id)
            .await
            .expect("marker")
            .is_some());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_delete_lease_blocks_capture_before_http() {
    let server = MockServer::start().await;
    mount_delete(&server).await;
    mount_user_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        let arrived = Arc::new(tokio::sync::Barrier::new(2));
        let release = Arc::new(tokio::sync::Barrier::new(2));
        let owner_users = users.clone();
        let owner_devices = devices.clone();
        let owner_device_users = device_users.clone();
        let owner_arrived = Arc::clone(&arrived);
        let owner_release = Arc::clone(&release);
        let owner_matrix = MatrixAdapter::new().expect("matrix");
        let pool = db.pool();
        let owner = tokio::spawn(async move {
            crate::domains::users::delete_user_before_local_commit(
                &owner_users,
                &owner_devices,
                &owner_device_users,
                &crate::database::repositories::UserDeviceRepository::new(pool.clone()),
                &crate::database::repositories::CredentialRepository::new(pool.clone()),
                &crate::database::repositories::EnrollmentRepository::new(pool.clone()),
                &EnrollmentSessionRepository::new(pool.clone()),
                &SyncJobRepository::new(pool),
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
        match users.matrix_operation_lease(user_id).await.expect("lease") {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Delete);
            }
            other => panic!("delete lease missing: {other:?}"),
        }
        let error = capture(
            &db,
            &MatrixAdapter::new().expect("matrix"),
            user_id,
            device_id,
        )
        .await
        .expect_err("capture overlaps deletion");
        assert_eq!(error, EnrollmentError::DeletionInProgress);
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
        release.wait().await;
        owner.await.expect("owner").expect("delete");
        let requests = server.received_requests().await.expect("requests");
        assert!(requests.iter().any(|request| {
            request
                .url
                .query()
                .is_some_and(|query| query.contains("action=delete"))
        }));
        assert!(!sent_user_set(&requests));
        assert!(!sent_enroll(&requests));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn an_expired_capture_lease_cannot_record_the_replacement() {
    let server = MockServer::start().await;
    mount_user_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        let mapping = ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        let gate = CaptureLeaseGate::new();
        let pool = db.pool();
        let capture_users = users.clone();
        let capture_devices = devices.clone();
        let capture_device_users = device_users.clone();
        let capture_gate = gate.clone();
        let running = tokio::spawn(async move {
            run_capture(
                &EnrollmentSessionRepository::new(pool.clone()),
                &capture_users,
                &capture_devices,
                &capture_device_users,
                &SyncJobRepository::new(pool),
                &test_vault(),
                &MatrixAdapter::new().expect("matrix"),
                Uuid::new_v4(),
                user_id,
                device_id,
                HardwareEnrollType::Biometric,
                Some(capture_gate),
            )
            .await
        });
        gate.arrive_acquired().await;
        gate.release_acquired().await;
        gate.arrive_before_provision().await;
        assert!(sent_user_set(
            &server.received_requests().await.expect("requests")
        ));
        sqlx::query(
            "UPDATE users SET matrix_operation_until = NOW() - INTERVAL '1 minute' WHERE id = $1",
        )
        .bind(user_id)
        .execute(&db.pool())
        .await
        .expect("expire");
        let now = Utc::now();
        let replacement = users
            .acquire_matrix_operation(
                user_id,
                MatrixOperation::Delete,
                now,
                now + Duration::hours(1),
            )
            .await
            .expect("replacement");
        assert_eq!(replacement.generation, 2);
        gate.release_before_provision().await;
        let error = match running.await.expect("capture") {
            Err(error) => error,
            Ok(_) => panic!("stale capture recorded success"),
        };
        assert_eq!(error, EnrollmentError::MatrixOperationStale);
        let stored = device_users
            .find_by_id(mapping.id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(stored.provisioned_at.is_none());
        assert!(!sent_enroll(
            &server.received_requests().await.expect("requests")
        ));
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("lease"),
            MatrixOperationLeaseView::Held(replacement)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_failed_lease_acquire_sends_no_capture_request() {
    let server = MockServer::start().await;
    mount_user_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        let gate = CaptureLeaseGate::new();
        gate.fail_acquire();
        let error = run_capture(
            &EnrollmentSessionRepository::new(db.pool()),
            &users,
            &devices,
            &device_users,
            &SyncJobRepository::new(db.pool()),
            &test_vault(),
            &MatrixAdapter::new().expect("matrix"),
            Uuid::new_v4(),
            user_id,
            device_id,
            HardwareEnrollType::Biometric,
            Some(gate),
        )
        .await;
        let error = match error {
            Err(error) => error,
            Ok(_) => panic!("acquire"),
        };
        assert_eq!(error, EnrollmentError::Unavailable);
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("lease"),
            MatrixOperationLeaseView::Idle { generation: 0 }
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_replaced_capture_lease_sends_no_later_enroll() {
    let server = MockServer::start().await;
    mount_user_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        let gate = CaptureLeaseGate::new();
        let pool = db.pool();
        let capture_users = users.clone();
        let capture_devices = devices.clone();
        let capture_device_users = device_users.clone();
        let capture_gate = gate.clone();
        let running = tokio::spawn(async move {
            run_capture(
                &EnrollmentSessionRepository::new(pool.clone()),
                &capture_users,
                &capture_devices,
                &capture_device_users,
                &SyncJobRepository::new(pool),
                &test_vault(),
                &MatrixAdapter::new().expect("matrix"),
                Uuid::new_v4(),
                user_id,
                device_id,
                HardwareEnrollType::Biometric,
                Some(capture_gate),
            )
            .await
        });
        gate.arrive_acquired().await;
        gate.release_acquired().await;
        gate.arrive_before_provision().await;
        gate.release_before_provision().await;
        gate.arrive_after_first_write().await;
        let now = Utc::now();
        let replacement = users
            .acquire_matrix_operation(
                user_id,
                MatrixOperation::Delete,
                now,
                now + Duration::hours(1),
            )
            .await
            .expect_err("current provision lease");
        assert!(matches!(replacement, MatrixOperationLeaseError::Busy));
        sqlx::query(
            "UPDATE users SET matrix_operation_until = NOW() - INTERVAL '1 minute' WHERE id = $1",
        )
        .bind(user_id)
        .execute(&db.pool())
        .await
        .expect("expire");
        let now = Utc::now();
        let replacement = users
            .acquire_matrix_operation(
                user_id,
                MatrixOperation::Delete,
                now,
                now + Duration::hours(1),
            )
            .await
            .expect("replacement");
        assert_eq!(replacement.generation, 2);
        gate.release_after_first_write().await;
        let error = match running.await.expect("capture") {
            Err(error) => error,
            Ok(_) => panic!("capture continued after losing the lease"),
        };
        assert_eq!(error, EnrollmentError::MatrixOperationStale);
        assert!(!sent_enroll(
            &server.received_requests().await.expect("requests")
        ));
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("lease"),
            MatrixOperationLeaseView::Held(replacement)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn a_failed_capture_renewal_sends_no_later_enroll() {
    let server = MockServer::start().await;
    mount_user_set(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let users = UserRepository::new(db.pool());
        let devices = DeviceRepository::new(db.pool());
        let device_users = DeviceUserRepository::new(db.pool());
        let user_id = add_user(&db, &users).await;
        let device_id = add_device(&db, &devices, port).await;
        ensure_mapping(&device_users, &users, &devices, user_id, device_id)
            .await
            .expect("mapping");
        let gate = CaptureLeaseGate::new();
        gate.fail_renew();
        let pool = db.pool();
        let capture_users = users.clone();
        let capture_devices = devices.clone();
        let capture_device_users = device_users.clone();
        let capture_gate = gate.clone();
        let running = tokio::spawn(async move {
            run_capture(
                &EnrollmentSessionRepository::new(pool.clone()),
                &capture_users,
                &capture_devices,
                &capture_device_users,
                &SyncJobRepository::new(pool),
                &test_vault(),
                &MatrixAdapter::new().expect("matrix"),
                Uuid::new_v4(),
                user_id,
                device_id,
                HardwareEnrollType::Biometric,
                Some(capture_gate),
            )
            .await
        });
        gate.arrive_acquired().await;
        let held = users.matrix_operation_lease(user_id).await.expect("lease");
        gate.release_acquired().await;
        gate.arrive_before_provision().await;
        gate.release_before_provision().await;
        gate.arrive_after_first_write().await;
        gate.release_after_first_write().await;
        let error = match running.await.expect("capture") {
            Err(error) => error,
            Ok(_) => panic!("capture continued after renewal failed"),
        };
        assert_eq!(error, EnrollmentError::Unavailable);
        assert!(!sent_enroll(
            &server.received_requests().await.expect("requests")
        ));
        assert_eq!(
            users.matrix_operation_lease(user_id).await.expect("lease"),
            held
        );
    })
    .await;
}

fn user_set_count(requests: &[wiremock::Request]) -> usize {
    requests
        .iter()
        .filter(|request| {
            request.url.path() == "/device.cgi/users"
                && request
                    .url
                    .query()
                    .is_some_and(|query| query.contains("action=set"))
                && request.headers.get("authorization").is_some()
        })
        .count()
}

async fn mount_rejected_set(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .and(query_param("action", "set"))
        .and(basic_auth("admin", PASSWORD))
        .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=24"))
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

async fn mount_delete(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .and(query_param("action", "delete"))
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

async fn mount_pin_set(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .and(query_param("action", "set"))
        .and(query_param("user-pin", "91827364"))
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

fn sent_enroll(requests: &[wiremock::Request]) -> bool {
    requests.iter().any(|request| {
        request.url.path() == "/device.cgi/enrolluser"
            && request
                .url
                .query()
                .is_some_and(|query| query.contains("action=enroll"))
    })
}
