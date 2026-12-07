//! Worker checks against PostgreSQL and a local HTTP stand-in.
//!
//! Ignored by default so `cargo test` stays offline. These tests do not talk
//! to a physical COSEC device.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use uuid::Uuid;

use crate::database::models::SyncJobRecord;
use crate::database::repositories::{
    CredentialRepository, DeviceRepository, DeviceUserRepository, EnrollmentRepository,
    LocalRemovalError, MatrixOperation, MatrixOperationLeaseView, NewSyncJob, SyncJobRepository,
    UserRepository, DELETE_USER, SET_PIN, SET_USER, STATUS_CLAIMED, STATUS_FAILED, STATUS_PENDING,
    STATUS_RETRY, STATUS_SUCCEEDED,
};
use crate::database::{run_isolated_test, IsolatedDatabase};
use crate::domains::credentials::create_credential;
use crate::domains::device_users::{ensure_mapping, mark_provisioned};
use crate::domains::devices::create_device;
use crate::domains::enrollments::{
    create_enrollment, get_enrollment, DeviceEnrollmentGate, EnrollmentStatus,
};
use crate::domains::users::create_user;
use crate::matrix::MatrixAdapter;
use crate::SecretVault;

use super::{
    run_once, shutdown_channel, DeviceCallGate, SyncContext, SyncWorkerConfig,
    SYNC_ENROLLMENT_REQUIRED, SYNC_OPERATION_UNSUPPORTED, SYNC_USER_NOT_PROVISIONED,
};
use wiremock::matchers::{basic_auth, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PASSWORD: &str = "door-secret-77";
const PIN: &str = "91827364";

fn test_vault() -> SecretVault {
    SecretVault::from_key([91u8; 32]).expect("vault")
}

fn worker_config() -> SyncWorkerConfig {
    SyncWorkerConfig::try_new(Duration::from_secs(30))
        .expect("lease")
        .with_max_attempts(5)
        .with_backoff(Duration::from_secs(30), Duration::from_secs(120))
        .with_concurrency(4)
        .with_idle(Duration::from_millis(20))
}

struct Fixture {
    users: UserRepository,
    devices: DeviceRepository,
    credentials: CredentialRepository,
    enrollments: EnrollmentRepository,
    jobs: SyncJobRepository,
    device_users: DeviceUserRepository,
    user_id: Uuid,
    device_id: Uuid,
}

async fn setup(db: &IsolatedDatabase, port: u16) -> Fixture {
    let pool = db.pool();
    let users = UserRepository::new(pool.clone());
    let devices = DeviceRepository::new(pool.clone());
    let credentials = CredentialRepository::new(pool.clone());
    let enrollments = EnrollmentRepository::new(pool.clone());
    let jobs = SyncJobRepository::new(pool.clone());
    let device_users = DeviceUserRepository::new(pool);
    let vault = test_vault();
    let user = create_user(
        &users,
        &format!("U{}", &Uuid::new_v4().simple().to_string()[..8]),
    )
    .await
    .expect("user");
    db.track_user(user.id);
    let device_id = add_device(db, &devices, &vault, "Worker Door", port).await;
    Fixture {
        users,
        devices,
        credentials,
        enrollments,
        jobs,
        device_users,
        user_id: user.id,
        device_id,
    }
}

async fn add_device(
    db: &IsolatedDatabase,
    devices: &DeviceRepository,
    vault: &SecretVault,
    name: &str,
    port: u16,
) -> Uuid {
    let device = create_device(
        devices,
        vault,
        &format!("{name} {}", Uuid::new_v4().simple()),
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

fn context(fx: &Fixture, matrix: MatrixAdapter, config: SyncWorkerConfig) -> SyncContext {
    SyncContext {
        jobs: fx.jobs.clone(),
        users: fx.users.clone(),
        devices: fx.devices.clone(),
        device_users: fx.device_users.clone(),
        credentials: fx.credentials.clone(),
        enrollments: fx.enrollments.clone(),
        vault: Arc::new(test_vault()),
        matrix,
        gate: DeviceEnrollmentGate::new(),
        config,
        only_devices: Some(vec![fx.device_id]),
        device_call_gate: None,
    }
}

async fn enqueue(
    fx: &Fixture,
    device_id: Uuid,
    user_id: Uuid,
    operation: &str,
    enrollment_id: Option<Uuid>,
) -> Uuid {
    let id = Uuid::new_v4();
    fx.jobs
        .insert(
            &NewSyncJob {
                id,
                device_id,
                user_id,
                enrollment_id,
                operation: operation.to_string(),
                next_attempt_at: None,
            },
            Utc::now(),
        )
        .await
        .expect("job");
    id
}

async fn jobs_for(fx: &Fixture, device_id: Uuid, user_id: Uuid) -> Vec<SyncJobRecord> {
    fx.jobs
        .find_for_device_users(device_id, &[user_id])
        .await
        .expect("jobs")
}

async fn enroll_pin(fx: &Fixture) -> Uuid {
    let credential = create_credential(
        &fx.credentials,
        &fx.users,
        &test_vault(),
        fx.user_id,
        "pin",
        PIN,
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
    enrollment.id
}

async fn mount_success(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .and(query_param("action", "set"))
        .and(basic_auth("admin", PASSWORD))
        .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
        .with_priority(1)
        .mount(server)
        .await;
    mount_challenge(server).await;
}

async fn mount_delayed_success(server: &MockServer, delay: Duration) {
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .and(query_param("action", "set"))
        .and(basic_auth("admin", PASSWORD))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("Response-Code=0")
                .set_delay(delay),
        )
        .with_priority(1)
        .mount(server)
        .await;
    mount_challenge(server).await;
}

async fn mount_pin_success(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .and(query_param("action", "set"))
        .and(query_param("user-pin", PIN))
        .and(basic_auth("admin", PASSWORD))
        .respond_with(ResponseTemplate::new(200).set_body_string("Response-Code=0"))
        .with_priority(1)
        .mount(server)
        .await;
    mount_challenge(server).await;
}

async fn mount_challenge(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/device.cgi/users"))
        .respond_with(
            ResponseTemplate::new(401).insert_header("WWW-Authenticate", "Basic realm=\"device\""),
        )
        .with_priority(5)
        .mount(server)
        .await;
}

async fn wait_until_claimed(fx: &Fixture, device_id: Uuid, user_id: Uuid) -> SyncJobRecord {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rows = jobs_for(fx, device_id, user_id).await;
        if let Some(job) = rows.into_iter().find(|job| job.status == STATUS_CLAIMED) {
            return job;
        }
        if std::time::Instant::now() > deadline {
            panic!("job was not claimed");
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn set_user_succeeds_and_marks_the_user_provisioned() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &context(&fx, MatrixAdapter::new().expect("matrix"), worker_config()),
            &rx,
        )
        .await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_SUCCEEDED);
        assert!(job.last_error_code.is_none());
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_some());
        assert_eq!(mapping.matrix_user_id, "VS000001");
        assert_eq!(mapping.matrix_ref_user_id, 10_000_001);
        let requests = server.received_requests().await.expect("requests");
        assert!(requests.iter().any(|request| {
            let query = request.url.query().unwrap_or("");
            query.contains("action=set")
                && query.contains("user-id=VS000001")
                && query.contains("ref-user-id=10000001")
                && !query.contains("user-pin")
        }));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn set_pin_after_provisioning_succeeds_without_leaking_the_secret() {
    let server = MockServer::start().await;
    mount_pin_success(&server).await;
    let port = server.address().port();
    let logs = install_capture();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        let enrollment_id = enroll_pin(&fx).await;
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
        enqueue(&fx, fx.device_id, fx.user_id, SET_PIN, Some(enrollment_id)).await;
        logs.lock().expect("logs").clear();
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &context(&fx, MatrixAdapter::new().expect("matrix"), worker_config()),
            &rx,
        )
        .await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_SUCCEEDED);
        assert!(job.last_error_code.is_none());
        let enrollment = get_enrollment(&fx.enrollments, enrollment_id)
            .await
            .expect("enrollment");
        assert_eq!(enrollment.status, EnrollmentStatus::Pending);
        let recorded = logs.lock().expect("logs").clone();
        assert!(!recorded.contains(PIN), "pin appeared in logs");
        assert!(!recorded.contains(PASSWORD), "password appeared in logs");
        assert!(!recorded.contains("user-pin"), "pin field appeared in logs");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn set_pin_before_provisioning_does_not_call_the_device() {
    let server = MockServer::start().await;
    mount_pin_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        let enrollment_id = enroll_pin(&fx).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_PIN, Some(enrollment_id)).await;
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &context(&fx, MatrixAdapter::new().expect("matrix"), worker_config()),
            &rx,
        )
        .await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_RETRY);
        assert_eq!(
            job.last_error_code.as_deref(),
            Some(SYNC_USER_NOT_PROVISIONED)
        );
        assert!(job.next_attempt_at.is_some());
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping");
        assert!(mapping.is_none());
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
        let enrollment = get_enrollment(&fx.enrollments, enrollment_id)
            .await
            .expect("enrollment");
        assert_eq!(enrollment.status, EnrollmentStatus::Pending);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn unreachable_device_is_retried_and_then_becomes_permanent() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("port");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let matrix = MatrixAdapter::new().expect("matrix");
        let (shutdown, rx) = shutdown_channel();
        let retrying =
            worker_config().with_backoff(Duration::from_millis(100), Duration::from_millis(200));
        run_once(&context(&fx, matrix.clone(), retrying), &rx).await;
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_RETRY);
        assert_eq!(job.last_error_code.as_deref(), Some("MATRIX_UNREACHABLE"));
        assert!(job.next_attempt_at.is_some());
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("allocated");
        assert!(mapping.provisioned_at.is_none());

        tokio::time::sleep(Duration::from_millis(400)).await;
        run_once(&context(&fx, matrix, retrying.with_max_attempts(1)), &rx).await;
        drop(shutdown);
        let finished = jobs_for(&fx, fx.device_id, fx.user_id)
            .await
            .into_iter()
            .find(|row| row.id == job.id)
            .expect("job");
        assert_eq!(finished.status, STATUS_FAILED);
        assert_eq!(
            finished.last_error_code.as_deref(),
            Some("MATRIX_UNREACHABLE")
        );
        assert!(finished.finished_at.is_some());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn authentication_failure_is_permanent() {
    let server = MockServer::start().await;
    mount_challenge(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &context(&fx, MatrixAdapter::new().expect("matrix"), worker_config()),
            &rx,
        )
        .await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_FAILED);
        assert_eq!(job.last_error_code.as_deref(), Some("MATRIX_AUTH_FAILED"));
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("allocated");
        assert!(mapping.provisioned_at.is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn missing_pin_enrollment_is_a_permanent_validation_failure() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_PIN, None).await;
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &context(&fx, MatrixAdapter::new().expect("matrix"), worker_config()),
            &rx,
        )
        .await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_FAILED);
        assert_eq!(
            job.last_error_code.as_deref(),
            Some(SYNC_ENROLLMENT_REQUIRED)
        );
        assert!(!job.last_error_code.unwrap().contains(PIN));
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn deletion_marker_returns_the_claim_without_calling_matrix() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        ensure_mapping(
            &fx.device_users,
            &fx.users,
            &fx.devices,
            fx.user_id,
            fx.device_id,
        )
        .await
        .expect("mapping");
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        sqlx::query("UPDATE users SET deletion_started_at = NOW() WHERE id = $1")
            .bind(fx.user_id)
            .execute(&db.pool())
            .await
            .expect("marker");
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &context(&fx, MatrixAdapter::new().expect("matrix"), worker_config()),
            &rx,
        )
        .await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_PENDING);
        assert_ne!(job.status, STATUS_CLAIMED);
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_none());
        let requests = server.received_requests().await.expect("requests");
        assert!(!requests.iter().any(|request| {
            request
                .url
                .query()
                .is_some_and(|query| query.contains("action=set"))
        }));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn marker_set_before_the_final_check_returns_the_claim_without_set() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let gate = DeviceCallGate::new();
        let mut ctx = context(&fx, MatrixAdapter::new().expect("matrix"), worker_config());
        ctx.device_call_gate = Some(gate.clone());
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let worker = tokio::spawn(async move { run_once(&running, &rx).await });
        gate.arrive_before().await;
        let claimed = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(claimed.status, STATUS_CLAIMED);
        sqlx::query("UPDATE users SET deletion_started_at = NOW() WHERE id = $1")
            .bind(fx.user_id)
            .execute(&db.pool())
            .await
            .expect("marker");
        gate.release_before().await;
        pass_lock_and_commit(&gate).await;
        worker.await.expect("worker");
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_PENDING);
        assert_eq!(job.claim_generation, claimed.claim_generation + 1);
        assert_eq!(job.attempt_count, (claimed.attempt_count - 1).max(0));
        assert!(fx
            .users
            .deletion_started_at(fx.user_id)
            .await
            .expect("marker read")
            .is_some());
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_none());
        assert!(!saw_user_set(&server).await);
        assert_eq!(
            fx.users
                .matrix_operation_lease(fx.user_id)
                .await
                .expect("lease"),
            MatrixOperationLeaseView::Idle { generation: 0 }
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn deletion_waits_while_the_final_check_holds_the_user_lock() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let gate = DeviceCallGate::new();
        let mut ctx = context(&fx, MatrixAdapter::new().expect("matrix"), worker_config());
        ctx.device_call_gate = Some(gate.clone());
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let worker = tokio::spawn(async move { run_once(&running, &rx).await });
        gate.arrive_before().await;
        gate.release_before().await;
        gate.arrive_locked().await;
        let users = fx.users.clone();
        let user_id = fx.user_id;
        let deletion = tokio::spawn(async move { users.begin_local_deletion(user_id).await });
        wait_for_user_row_lock(&db.pool()).await;
        assert!(fx
            .users
            .deletion_started_at(fx.user_id)
            .await
            .expect("marker read")
            .is_none());
        gate.release_locked().await;
        // Production does not wait here. The barrier only lets this test read
        // deletion's result before HTTP starts. The check's commit still does
        // not order the marker write against the later request.
        gate.arrive_committed().await;
        match deletion.await.expect("deletion task") {
            Err(LocalRemovalError::Blocked) => {}
            other => panic!("expected the claimed job to block deletion, got {other:?}"),
        }
        assert!(fx
            .users
            .deletion_started_at(fx.user_id)
            .await
            .expect("marker read")
            .is_none());
        gate.release_committed().await;
        gate.arrive_finished().await;
        gate.release_finished().await;
        worker.await.expect("worker");
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_SUCCEEDED);
        assert!(saw_user_set(&server).await);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn a_replaced_claim_generation_is_not_sent() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        let job_id = enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let gate = DeviceCallGate::new();
        let mut ctx = context(&fx, MatrixAdapter::new().expect("matrix"), worker_config());
        ctx.device_call_gate = Some(gate.clone());
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let worker = tokio::spawn(async move { run_once(&running, &rx).await });
        gate.arrive_before().await;
        let claimed = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(claimed.id, job_id);
        assert_eq!(claimed.status, STATUS_CLAIMED);
        sqlx::query(
            "UPDATE sync_jobs SET claim_generation = claim_generation + 1 WHERE id = $1 AND status = 'claimed'",
        )
        .bind(job_id)
        .execute(&db.pool())
        .await
        .expect("generation");
        gate.release_before().await;
        pass_lock_and_commit(&gate).await;
        worker.await.expect("worker");
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_CLAIMED);
        assert_eq!(job.claim_generation, claimed.claim_generation + 1);
        assert_eq!(job.attempt_count, claimed.attempt_count);
        assert!(!saw_user_set(&server).await);
        assert_eq!(
            fx.users
                .matrix_operation_lease(fx.user_id)
                .await
                .expect("lease"),
            MatrixOperationLeaseView::Idle { generation: 0 }
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn the_provision_lease_is_held_before_set_user_http() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let gate = DeviceCallGate::new();
        let mut ctx = context(&fx, MatrixAdapter::new().expect("matrix"), worker_config());
        ctx.device_call_gate = Some(gate.clone());
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let worker = tokio::spawn(async move { run_once(&running, &rx).await });
        pass_lock(&gate).await;
        gate.arrive_committed().await;
        let held = fx
            .users
            .matrix_operation_lease(fx.user_id)
            .await
            .expect("lease");
        let MatrixOperationLeaseView::Held(lease) = held else {
            panic!("provision lease was not acquired before HTTP");
        };
        assert_eq!(lease.operation, MatrixOperation::Provision);
        assert!(!saw_user_set(&server).await);
        gate.release_committed().await;
        pass_finished(&gate).await;
        worker.await.expect("worker");
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_SUCCEEDED);
        assert!(saw_user_set(&server).await);
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_some());
        assert_eq!(
            fx.users
                .matrix_operation_lease(fx.user_id)
                .await
                .expect("released"),
            MatrixOperationLeaseView::Idle {
                generation: lease.generation
            }
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn the_provision_lease_is_held_before_set_pin_http() {
    let server = MockServer::start().await;
    mount_pin_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        let enrollment_id = enroll_pin(&fx).await;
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
        enqueue(&fx, fx.device_id, fx.user_id, SET_PIN, Some(enrollment_id)).await;
        let gate = DeviceCallGate::new();
        let mut ctx = context(&fx, MatrixAdapter::new().expect("matrix"), worker_config());
        ctx.device_call_gate = Some(gate.clone());
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let worker = tokio::spawn(async move { run_once(&running, &rx).await });
        pass_lock(&gate).await;
        gate.arrive_committed().await;
        match fx
            .users
            .matrix_operation_lease(fx.user_id)
            .await
            .expect("lease")
        {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Provision);
            }
            other => panic!("provision lease was not acquired before HTTP: {other:?}"),
        }
        assert!(!saw_pin_set(&server).await);
        gate.release_committed().await;
        pass_finished(&gate).await;
        worker.await.expect("worker");
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_SUCCEEDED);
        assert!(saw_pin_set(&server).await);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn an_unexpired_lease_returns_the_claim_without_http() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        let now = Utc::now();
        let held = fx
            .users
            .acquire_matrix_operation(
                fx.user_id,
                MatrixOperation::Delete,
                now,
                now + ChronoDuration::hours(1),
            )
            .await
            .expect("existing lease");
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &context(&fx, MatrixAdapter::new().expect("matrix"), worker_config()),
            &rx,
        )
        .await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_PENDING);
        assert_eq!(job.attempt_count, 0);
        assert!(!saw_user_set(&server).await);
        assert_eq!(
            fx.users
                .matrix_operation_lease(fx.user_id)
                .await
                .expect("lease"),
            MatrixOperationLeaseView::Held(held)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn a_replaced_operation_lease_does_not_finish_or_release() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let gate = DeviceCallGate::new();
        let mut ctx = context(&fx, MatrixAdapter::new().expect("matrix"), worker_config());
        ctx.device_call_gate = Some(gate.clone());
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let worker = tokio::spawn(async move { run_once(&running, &rx).await });
        pass_lock(&gate).await;
        gate.arrive_committed().await;
        gate.release_committed().await;
        gate.arrive_finished().await;
        let newer = Utc::now() + ChronoDuration::hours(3);
        sqlx::query(
            r#"
            UPDATE users
            SET matrix_operation_generation = matrix_operation_generation + 1,
                matrix_operation_until = $2
            WHERE id = $1
            "#,
        )
        .bind(fx.user_id)
        .bind(newer)
        .execute(&db.pool())
        .await
        .expect("replace lease");
        gate.release_finished().await;
        worker.await.expect("worker");
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_CLAIMED);
        assert!(saw_user_set(&server).await);
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_none());
        match fx
            .users
            .matrix_operation_lease(fx.user_id)
            .await
            .expect("lease")
        {
            MatrixOperationLeaseView::Held(lease) => {
                assert_eq!(lease.operation, MatrixOperation::Provision);
                assert_eq!(lease.generation, 2);
                assert!(lease.until > Utc::now() + ChronoDuration::hours(2));
            }
            other => panic!("newer lease was released: {other:?}"),
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn an_expired_lease_is_acquired_again_and_the_old_worker_cannot_finish() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let gate = DeviceCallGate::new();
        let mut ctx = context(&fx, MatrixAdapter::new().expect("matrix"), worker_config());
        ctx.device_call_gate = Some(gate.clone());
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let worker = tokio::spawn(async move { run_once(&running, &rx).await });
        pass_lock(&gate).await;
        gate.arrive_committed().await;
        gate.release_committed().await;
        gate.arrive_finished().await;
        assert!(saw_user_set(&server).await);
        sqlx::query(
            "UPDATE users SET matrix_operation_until = NOW() - INTERVAL '1 minute' WHERE id = $1",
        )
        .bind(fx.user_id)
        .execute(&db.pool())
        .await
        .expect("expire");
        let now = Utc::now();
        let replacement = fx
            .users
            .acquire_matrix_operation(
                fx.user_id,
                MatrixOperation::Provision,
                now,
                now + ChronoDuration::hours(2),
            )
            .await
            .expect("replacement");
        assert_eq!(replacement.generation, 2);
        gate.release_finished().await;
        worker.await.expect("worker");
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_CLAIMED);
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_none());
        assert_eq!(
            fx.users
                .matrix_operation_lease(fx.user_id)
                .await
                .expect("lease"),
            MatrixOperationLeaseView::Held(replacement)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn http_failure_releases_the_matching_provision_lease() {
    let server = MockServer::start().await;
    mount_challenge(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &context(&fx, MatrixAdapter::new().expect("matrix"), worker_config()),
            &rx,
        )
        .await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_FAILED);
        assert_eq!(job.last_error_code.as_deref(), Some("MATRIX_AUTH_FAILED"));
        assert_eq!(job.attempt_count, 1);
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_none());
        assert_eq!(
            fx.users
                .matrix_operation_lease(fx.user_id)
                .await
                .expect("lease"),
            MatrixOperationLeaseView::Idle { generation: 1 }
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn a_failed_lease_read_does_not_finish_the_job_or_release_the_lease() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let gate = DeviceCallGate::new();
        gate.fail_completion_read();
        let mut ctx = context(&fx, MatrixAdapter::new().expect("matrix"), worker_config());
        ctx.device_call_gate = Some(gate.clone());
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let worker = tokio::spawn(async move { run_once(&running, &rx).await });
        pass_lock(&gate).await;
        gate.arrive_committed().await;
        let held = fx
            .users
            .matrix_operation_lease(fx.user_id)
            .await
            .expect("lease");
        gate.release_committed().await;
        pass_finished(&gate).await;
        worker.await.expect("worker");
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_CLAIMED);
        assert!(saw_user_set(&server).await);
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_none());
        assert_eq!(
            fx.users
                .matrix_operation_lease(fx.user_id)
                .await
                .expect("lease"),
            held
        );
    })
    .await;
}

async fn pass_lock(gate: &DeviceCallGate) {
    gate.arrive_before().await;
    gate.release_before().await;
    gate.arrive_locked().await;
    gate.release_locked().await;
}

async fn pass_finished(gate: &DeviceCallGate) {
    gate.arrive_finished().await;
    gate.release_finished().await;
}

async fn pass_lock_and_commit(gate: &DeviceCallGate) {
    gate.arrive_locked().await;
    gate.release_locked().await;
    gate.arrive_committed().await;
    gate.release_committed().await;
}

async fn wait_for_user_row_lock(pool: &crate::database::DbPool) {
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
            panic!("deletion did not wait on the user row");
        }
        tokio::task::yield_now().await;
    }
}

async fn saw_pin_set(server: &MockServer) -> bool {
    server
        .received_requests()
        .await
        .expect("requests")
        .iter()
        .any(|request| {
            request
                .url
                .query()
                .is_some_and(|query| query.contains("action=set") && query.contains("user-pin="))
        })
}

async fn saw_user_set(server: &MockServer) -> bool {
    server
        .received_requests()
        .await
        .expect("requests")
        .iter()
        .any(|request| {
            request
                .url
                .query()
                .is_some_and(|query| query.contains("action=set"))
        })
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn delete_user_is_unsupported_and_is_not_sent() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, DELETE_USER, None).await;
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &context(&fx, MatrixAdapter::new().expect("matrix"), worker_config()),
            &rx,
        )
        .await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_FAILED);
        assert_eq!(
            job.last_error_code.as_deref(),
            Some(SYNC_OPERATION_UNSUPPORTED)
        );
        assert_ne!(job.status, STATUS_SUCCEEDED);
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn a_stale_claim_cannot_record_success_after_a_newer_worker_finishes() {
    let server = MockServer::start().await;
    mount_delayed_success(&server, Duration::from_millis(1200)).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        let job_id = enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let matrix = MatrixAdapter::new().expect("matrix");
        let ctx = context(&fx, matrix, worker_config());
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let first = tokio::spawn(async move { run_once(&running, &rx).await });
        let claimed = wait_until_claimed(&fx, fx.device_id, fx.user_id).await;
        let stale_generation = claimed.claim_generation;
        let recovered = fx
            .jobs
            .recover_expired_claims(Utc::now(), Utc::now(), Some(&[fx.device_id]))
            .await
            .expect("recover");
        assert_eq!(recovered, 1);
        first.await.expect("first pass");
        let pending = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(pending.status, STATUS_PENDING);
        assert_ne!(pending.claim_generation, stale_generation);
        server.reset().await;
        mount_success(&server).await;
        let (kept, rx) = shutdown_channel();
        run_once(&ctx, &rx).await;
        drop(shutdown);
        drop(kept);
        let finished = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(finished.status, STATUS_SUCCEEDED);
        let overwritten = fx
            .jobs
            .record_success(job_id, stale_generation, Utc::now())
            .await
            .expect("stale write");
        assert!(overwritten.is_none());
        let still = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(still.status, STATUS_SUCCEEDED);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn an_expired_lease_is_recovered_and_the_old_generation_cannot_finish() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        let job_id = enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let past = Utc::now() - ChronoDuration::hours(2);
        let claimed = fx
            .jobs
            .claim_eligible(Some(fx.device_id), past, 1)
            .await
            .expect("claim");
        let stale_generation = claimed[0].claim_generation;
        let (shutdown, rx) = shutdown_channel();
        run_once(
            &context(&fx, MatrixAdapter::new().expect("matrix"), worker_config()),
            &rx,
        )
        .await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_SUCCEEDED);
        assert_ne!(job.claim_generation, stale_generation);
        let overwritten = fx
            .jobs
            .record_success(job_id, stale_generation, Utc::now())
            .await
            .expect("stale");
        assert!(overwritten.is_none());
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_some());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn cancellation_leaves_the_claim_and_a_restart_can_finish_it() {
    let server = MockServer::start().await;
    mount_delayed_success(&server, Duration::from_secs(20)).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let ctx = context(&fx, MatrixAdapter::new().expect("matrix"), worker_config());
        let (shutdown, rx) = shutdown_channel();
        let running = ctx.clone();
        let task = tokio::spawn(async move { run_once(&running, &rx).await });
        let claimed = wait_until_claimed(&fx, fx.device_id, fx.user_id).await;
        shutdown.request();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("shutdown did not wait for the device")
            .expect("task");
        let parked = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(parked.id, claimed.id);
        assert_eq!(parked.status, STATUS_CLAIMED);
        assert!(parked.finished_at.is_none());
        server.reset().await;
        mount_success(&server).await;
        fx.jobs
            .recover_expired_claims(Utc::now(), Utc::now(), Some(&[fx.device_id]))
            .await
            .expect("recover");
        let (shutdown, rx) = shutdown_channel();
        run_once(&ctx, &rx).await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_SUCCEEDED);
        let mapping = fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .expect("row");
        assert!(mapping.provisioned_at.is_some());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn one_pass_claims_at_most_the_configured_number_of_devices() {
    let mut servers = Vec::new();
    for _ in 0..4 {
        let server = MockServer::start().await;
        mount_success(&server).await;
        servers.push(server);
    }
    let ports: Vec<u16> = servers
        .iter()
        .map(|server| server.address().port())
        .collect();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, ports[0]).await;
        let vault = test_vault();
        let mut device_ids = vec![fx.device_id];
        for port in ports.iter().skip(1) {
            device_ids.push(add_device(&db, &fx.devices, &vault, "Extra", *port).await);
        }
        for device_id in &device_ids {
            enqueue(&fx, *device_id, fx.user_id, SET_USER, None).await;
        }
        let config = worker_config().with_concurrency(2);
        let (shutdown, rx) = shutdown_channel();
        let mut ctx = context(&fx, MatrixAdapter::new().expect("matrix"), config);
        ctx.only_devices = Some(device_ids.clone());
        let pass = run_once(&ctx, &rx).await;
        drop(shutdown);
        assert_eq!(pass.claimed, 2);
        let mut succeeded = 0;
        let mut pending = 0;
        for device_id in &device_ids {
            let job = jobs_for(&fx, *device_id, fx.user_id).await.remove(0);
            match job.status.as_str() {
                STATUS_SUCCEEDED => succeeded += 1,
                STATUS_PENDING => pending += 1,
                other => panic!("unexpected status {other}"),
            }
        }
        // The same person has one provision lease. A second claimed device
        // finishes in this pass only after the first generation is released.
        assert!(succeeded >= 1 && succeeded <= 2);
        assert_eq!(pending, device_ids.len() - succeeded);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn two_workers_finish_different_devices_once_each() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    mount_success(&first).await;
    mount_success(&second).await;
    let first_port = first.address().port();
    let second_port = second.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, first_port).await;
        let other = add_device(&db, &fx.devices, &test_vault(), "Second", second_port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        enqueue(&fx, other, fx.user_id, SET_USER, None).await;
        let config = worker_config().with_concurrency(1);
        let gate = DeviceCallGate::new();
        let mut left = context(&fx, MatrixAdapter::new().expect("matrix"), config);
        left.only_devices = Some(vec![fx.device_id, other]);
        left.device_call_gate = Some(gate.clone());
        let (shutdown, rx_left) = shutdown_channel();
        let running = left.clone();
        let first = tokio::spawn(async move { run_once(&running, &rx_left).await });
        pass_lock(&gate).await;
        gate.arrive_committed().await;
        let mut right = left.clone();
        right.device_call_gate = None;
        let (kept, rx_right) = shutdown_channel();
        run_once(&right, &rx_right).await;
        drop(kept);
        gate.release_committed().await;
        pass_finished(&gate).await;
        first.await.expect("first worker");
        drop(shutdown);
        let mut succeeded = 0;
        let mut pending = 0;
        for device_id in [fx.device_id, other] {
            let job = jobs_for(&fx, device_id, fx.user_id).await.remove(0);
            match job.status.as_str() {
                STATUS_SUCCEEDED => {
                    succeeded += 1;
                    assert_eq!(job.attempt_count, 1);
                }
                STATUS_PENDING => pending += 1,
                other_status => panic!("unexpected status {other_status}"),
            }
        }
        assert_eq!(succeeded, 1);
        assert_eq!(pending, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn an_enrollment_in_progress_defers_the_job_without_calling_the_device() {
    let server = MockServer::start().await;
    mount_success(&server).await;
    let port = server.address().port();
    run_isolated_test(move |db| async move {
        let fx = setup(&db, port).await;
        enqueue(&fx, fx.device_id, fx.user_id, SET_USER, None).await;
        let ctx = context(&fx, MatrixAdapter::new().expect("matrix"), worker_config());
        ctx.gate
            .try_acquire(fx.device_id, Uuid::new_v4())
            .expect("gate");
        let (shutdown, rx) = shutdown_channel();
        run_once(&ctx, &rx).await;
        drop(shutdown);
        let job = jobs_for(&fx, fx.device_id, fx.user_id).await.remove(0);
        assert_eq!(job.status, STATUS_PENDING);
        assert_eq!(job.attempt_count, 0);
        assert!(job.next_attempt_at.is_some());
        assert!(server
            .received_requests()
            .await
            .expect("requests")
            .is_empty());
    })
    .await;
}

static CAPTURE: OnceLock<Arc<Mutex<String>>> = OnceLock::new();

fn install_capture() -> Arc<Mutex<String>> {
    CAPTURE
        .get_or_init(|| {
            let buf = Arc::new(Mutex::new(String::new()));
            let subscriber = Capture {
                buf: Arc::clone(&buf),
                next: AtomicU64::new(1),
            };
            tracing::subscriber::set_global_default(subscriber).expect("log capture");
            buf
        })
        .clone()
}

struct Capture {
    buf: Arc<Mutex<String>>,
    next: AtomicU64,
}

struct FieldCapture<'a>(&'a mut String);

impl Visit for FieldCapture<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let _ = std::fmt::Write::write_fmt(self.0, format_args!(" {}={:?}", field.name(), value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let _ = std::fmt::Write::write_fmt(self.0, format_args!(" {}={}", field.name(), value));
    }
}

impl Subscriber for Capture {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        let mut text = String::new();
        span.record(&mut FieldCapture(&mut text));
        self.push(span.metadata().name(), &text);
        Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed).max(1))
    }

    fn record(&self, _span: &Id, values: &Record<'_>) {
        let mut text = String::new();
        values.record(&mut FieldCapture(&mut text));
        self.push("span", &text);
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut text = String::new();
        event.record(&mut FieldCapture(&mut text));
        self.push(event.metadata().target(), &text);
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

impl Capture {
    fn push(&self, name: &str, fields: &str) {
        let mut buf = self.buf.lock().expect("logs");
        buf.push_str(name);
        buf.push_str(fields);
        buf.push('\n');
    }
}
