//! PostgreSQL checks for assigned-user sync.
//!
//! The command plans jobs and does not call Matrix. Ignored by default so
//! `cargo test` stays offline-friendly.

use chrono::Utc;
use uuid::Uuid;
use wiremock::MockServer;

use crate::database::repositories::{
    CredentialRepository, DeviceRepository, DeviceUserRepository, EnrollmentRepository,
    SyncJobRepository, UserDeviceRepository, UserRepository, STATUS_CLAIMED, STATUS_FAILED,
    STATUS_PENDING, STATUS_RETRY,
};
use crate::database::{run_isolated_test, DbPool, IsolatedDatabase};
use crate::domains::device_users::{ensure_mapping, mark_provisioned};
use crate::domains::devices::{create_device, deactivate_device};
use crate::domains::synchronization::{sync_assigned_users, SyncError, SyncUsersResult};
use crate::domains::user_devices::assign_user_device;
use crate::domains::users::{create_user, deactivate_user};
use crate::DevicePasswordVault;

struct Repos {
    users: UserRepository,
    devices: DeviceRepository,
    assignments: UserDeviceRepository,
    mappings: DeviceUserRepository,
    enrollments: EnrollmentRepository,
    credentials: CredentialRepository,
    jobs: SyncJobRepository,
    vault: DevicePasswordVault,
}

fn repos(pool: DbPool) -> Repos {
    let vault = DevicePasswordVault::from_key([9u8; 32]).expect("vault");
    Repos {
        users: UserRepository::new(pool.clone()),
        devices: DeviceRepository::new(pool.clone()),
        assignments: UserDeviceRepository::new(pool.clone()),
        mappings: DeviceUserRepository::new(pool.clone()),
        enrollments: EnrollmentRepository::new(pool.clone()),
        credentials: CredentialRepository::new(pool.clone()),
        jobs: SyncJobRepository::new(pool),
        vault,
    }
}

async fn sync(
    repos: &Repos,
    device_id: Uuid,
    user_ids: &[Uuid],
) -> Result<SyncUsersResult, SyncError> {
    sync_assigned_users(
        &repos.users,
        &repos.devices,
        &repos.assignments,
        &repos.mappings,
        &repos.enrollments,
        &repos.credentials,
        &repos.jobs,
        &repos.vault,
        device_id,
        user_ids,
    )
    .await
}

async fn door(db: &IsolatedDatabase, repos: &Repos, host: &str, port: i32) -> Uuid {
    let device = create_device(
        &repos.devices,
        &repos.vault,
        &format!("Sync Door {}", Uuid::new_v4()),
        host,
        Some(port),
        None,
        "admin",
        "secret",
    )
    .await
    .expect("device");
    db.track_device(device.id);
    device.id
}

async fn person(db: &IsolatedDatabase, repos: &Repos) -> Uuid {
    let user = create_user(
        &repos.users,
        &format!("Door{}", &Uuid::new_v4().simple().to_string()[..8]),
    )
    .await
    .expect("user");
    db.track_user(user.id);
    user.id
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn assigned_user_is_queued_without_calling_the_device() {
    let server = MockServer::start().await;
    run_isolated_test(|db| async move {
        let repos = repos(db.pool());
        let user_id = person(&db, &repos).await;
        let device_id = door(&db, &repos, "127.0.0.1", i32::from(server.address().port())).await;
        let before = repos
            .devices
            .find_by_id(device_id)
            .await
            .expect("device")
            .expect("row");
        assign_user_device(
            &repos.users,
            &repos.devices,
            &repos.assignments,
            user_id,
            device_id,
        )
        .await
        .expect("assign");

        let result = sync(&repos, device_id, &[user_id]).await.expect("sync");

        assert!(result.synced.is_empty());
        assert!(result.failed.is_empty());
        assert_eq!(result.queued.len(), 1);
        assert_eq!(result.queued[0].user_id, user_id);
        assert_eq!(result.queued[0].status, STATUS_PENDING);
        assert!(repos
            .mappings
            .find_by_user_and_device(user_id, device_id)
            .await
            .expect("mapping")
            .is_none());
        let jobs = repos
            .jobs
            .find_by_device_and_status(device_id, STATUS_PENDING, 10)
            .await
            .expect("jobs");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].operation, "set_user");
        assert!(jobs[0].enrollment_id.is_none());
        let after = repos
            .devices
            .find_by_id(device_id)
            .await
            .expect("device")
            .expect("row");
        assert_eq!(after.connection_status, before.connection_status);
        assert!(server.received_requests().await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn a_provisioned_user_is_reported_as_synced_without_a_new_job() {
    let server = MockServer::start().await;
    run_isolated_test(|db| async move {
        let repos = repos(db.pool());
        let user_id = person(&db, &repos).await;
        let device_id = door(&db, &repos, "127.0.0.1", i32::from(server.address().port())).await;
        assign_user_device(
            &repos.users,
            &repos.devices,
            &repos.assignments,
            user_id,
            device_id,
        )
        .await
        .expect("assign");
        let mapping = ensure_mapping(
            &repos.mappings,
            &repos.users,
            &repos.devices,
            user_id,
            device_id,
        )
        .await
        .expect("mapping");
        let provisioned = mark_provisioned(&repos.mappings, mapping.id)
            .await
            .expect("provisioned");

        let result = sync(&repos, device_id, &[user_id]).await.expect("sync");

        assert!(result.queued.is_empty());
        assert!(result.failed.is_empty());
        assert_eq!(result.synced.len(), 1);
        assert_eq!(result.synced[0].user_id, user_id);
        assert_eq!(result.synced[0].matrix_user_id, provisioned.matrix_user_id);
        assert_eq!(
            result.synced[0].matrix_ref_user_id,
            provisioned.matrix_ref_user_id
        );
        assert_eq!(
            result.synced[0].provisioned_at,
            provisioned.provisioned_at.expect("timestamp")
        );
        let jobs = repos
            .jobs
            .find_for_device_users(device_id, &[user_id])
            .await
            .expect("jobs");
        assert!(jobs.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn pending_claimed_and_retry_jobs_stay_unfinished() {
    run_isolated_test(|db| async move {
        let repos = repos(db.pool());
        let user_id = person(&db, &repos).await;
        let device_id = door(&db, &repos, "10.1.1.1", 80).await;
        assign_user_device(
            &repos.users,
            &repos.devices,
            &repos.assignments,
            user_id,
            device_id,
        )
        .await
        .expect("assign");
        let now = Utc::now();

        let pending = sync(&repos, device_id, &[user_id]).await.expect("pending");
        assert_eq!(pending.queued[0].status, STATUS_PENDING);
        assert!(pending.synced.is_empty());

        let claimed = repos
            .jobs
            .claim_eligible(Some(device_id), now, 1)
            .await
            .expect("claim");
        assert_eq!(claimed.len(), 1);
        let while_claimed = sync(&repos, device_id, &[user_id]).await.expect("claimed");
        assert!(while_claimed.synced.is_empty());
        assert_eq!(while_claimed.queued.len(), 1);
        assert_eq!(while_claimed.queued[0].status, STATUS_CLAIMED);
        let still_one = repos
            .jobs
            .find_for_device_users(device_id, &[user_id])
            .await
            .expect("jobs");
        assert_eq!(still_one.len(), 1);

        repos
            .jobs
            .record_retry(
                claimed[0].id,
                claimed[0].claim_generation,
                now,
                now,
                "MATRIX_TIMEOUT",
            )
            .await
            .expect("retry")
            .expect("row");
        let while_retry = sync(&repos, device_id, &[user_id]).await.expect("retry");
        assert!(while_retry.synced.is_empty());
        assert!(while_retry.failed.is_empty());
        assert_eq!(while_retry.queued[0].status, STATUS_RETRY);
        let jobs = repos
            .jobs
            .find_by_device_and_status(device_id, STATUS_RETRY, 10)
            .await
            .expect("retry rows");
        assert_eq!(jobs.len(), 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn a_failed_job_is_reported_and_not_replaced() {
    run_isolated_test(|db| async move {
        let repos = repos(db.pool());
        let user_id = person(&db, &repos).await;
        let device_id = door(&db, &repos, "10.1.1.2", 80).await;
        assign_user_device(
            &repos.users,
            &repos.devices,
            &repos.assignments,
            user_id,
            device_id,
        )
        .await
        .expect("assign");
        let now = Utc::now();
        sync(&repos, device_id, &[user_id]).await.expect("queue");
        let claimed = repos
            .jobs
            .claim_eligible(Some(device_id), now, 1)
            .await
            .expect("claim");
        repos
            .jobs
            .record_failure(
                claimed[0].id,
                claimed[0].claim_generation,
                now,
                "MATRIX_AUTH_FAILED",
            )
            .await
            .expect("fail")
            .expect("row");

        let again = sync(&repos, device_id, &[user_id]).await.expect("again");

        assert!(again.synced.is_empty());
        assert!(again.queued.is_empty());
        assert_eq!(again.failed.len(), 1);
        assert_eq!(again.failed[0].user_id, user_id);
        assert_eq!(again.failed[0].code, "MATRIX_AUTH_FAILED");
        let failed = repos
            .jobs
            .find_by_device_and_status(device_id, STATUS_FAILED, 10)
            .await
            .expect("failed");
        assert_eq!(failed.len(), 1);
        let pending = repos
            .jobs
            .find_by_device_and_status(device_id, STATUS_PENDING, 10)
            .await
            .expect("pending");
        assert!(pending.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn invalid_assignment_and_inactive_device_do_not_queue_jobs() {
    run_isolated_test(|db| async move {
        let repos = repos(db.pool());
        let user_id = person(&db, &repos).await;
        let device_id = door(&db, &repos, "10.1.1.3", 80).await;

        let missing = sync(&repos, device_id, &[user_id])
            .await
            .expect("unassigned");
        assert!(missing.synced.is_empty());
        assert!(missing.queued.is_empty());
        assert_eq!(missing.failed[0].code, "USER_DEVICE_NOT_FOUND");

        assign_user_device(
            &repos.users,
            &repos.devices,
            &repos.assignments,
            user_id,
            device_id,
        )
        .await
        .expect("assign");
        deactivate_user(&repos.users, user_id)
            .await
            .expect("deactivate user");
        let inactive_user = sync(&repos, device_id, &[user_id])
            .await
            .expect("inactive user");
        assert!(inactive_user.queued.is_empty());
        assert_eq!(inactive_user.failed[0].code, "USER_INACTIVE");

        deactivate_device(&repos.devices, device_id)
            .await
            .expect("deactivate device");
        let error = sync(&repos, device_id, &[user_id])
            .await
            .expect_err("inactive device");
        assert_eq!(error, SyncError::DeviceInactive);
        let jobs = repos
            .jobs
            .find_for_device_users(device_id, &[user_id])
            .await
            .expect("jobs");
        assert!(jobs.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database named in TEST_DATABASE_URL"]
async fn empty_and_oversized_requests_fail_before_planning() {
    run_isolated_test(|db| async move {
        let repos = repos(db.pool());
        let device_id = Uuid::new_v4();
        let empty = sync(&repos, device_id, &[]).await.expect_err("empty");
        assert_eq!(empty, SyncError::NoUsers);
        let ids: Vec<Uuid> = (0..201).map(|_| Uuid::new_v4()).collect();
        let too_many = sync(&repos, device_id, &ids).await.expect_err("many");
        assert_eq!(too_many, SyncError::TooMany);
    })
    .await;
}
