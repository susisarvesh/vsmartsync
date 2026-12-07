//! Planner checks. Ignored by default so `cargo test` stays offline.
//!
//! The planner inserts jobs only. It does not call Matrix and does not change
//! enrollment status.

use chrono::Utc;
use uuid::Uuid;
use vsmart_sync_lib::database::models::EnrollmentWriteRecord;
use vsmart_sync_lib::database::repositories::{
    CredentialRepository, DeviceRepository, EnrollmentRepository, SyncJobRepository,
    UserDeviceRepository, UserRepository, SET_PIN, SET_USER, STATUS_FAILED, STATUS_PENDING,
};
use vsmart_sync_lib::database::{run_isolated_test, IsolatedDatabase};
use vsmart_sync_lib::domains::credentials::{create_credential, deactivate_credential};
use vsmart_sync_lib::domains::device_users::{ensure_mapping, mark_provisioned};
use vsmart_sync_lib::domains::devices::{create_device, deactivate_device};
use vsmart_sync_lib::domains::enrollments::{
    cancel_enrollment, create_enrollment, get_enrollment, EnrollmentStatus,
};
use vsmart_sync_lib::domains::synchronization::{
    plan_device, PlanError, SKIP_CREDENTIAL_INACTIVE, SKIP_CREDENTIAL_OWNERSHIP,
    SKIP_CREDENTIAL_UNSUPPORTED, SKIP_USER_INACTIVE,
};
use vsmart_sync_lib::domains::user_devices::assign_user_device;
use vsmart_sync_lib::domains::users::{create_user, deactivate_user};
use vsmart_sync_lib::SecretVault;

fn test_vault() -> SecretVault {
    SecretVault::from_key([91u8; 32]).expect("vault")
}

struct Fixture {
    users: UserRepository,
    devices: DeviceRepository,
    credentials: CredentialRepository,
    enrollments: EnrollmentRepository,
    jobs: SyncJobRepository,
    assignments: UserDeviceRepository,
    device_users: vsmart_sync_lib::database::repositories::DeviceUserRepository,
    user_id: Uuid,
    device_id: Uuid,
}

async fn setup(db: &IsolatedDatabase) -> Fixture {
    let pool = db.pool();
    let users = UserRepository::new(pool.clone());
    let devices = DeviceRepository::new(pool.clone());
    let credentials = CredentialRepository::new(pool.clone());
    let enrollments = EnrollmentRepository::new(pool.clone());
    let jobs = SyncJobRepository::new(pool.clone());
    let assignments = UserDeviceRepository::new(pool.clone());
    let device_users = vsmart_sync_lib::database::repositories::DeviceUserRepository::new(pool);
    let vault = test_vault();
    let user = create_user(&users, &format!("Plan User {}", Uuid::new_v4()))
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
        users,
        devices,
        credentials,
        enrollments,
        jobs,
        assignments,
        device_users,
        user_id: user.id,
        device_id: device.id,
    }
}

async fn enroll_pin(fx: &Fixture, user_id: Uuid) -> Uuid {
    let vault = test_vault();
    let credential = create_credential(&fx.credentials, &fx.users, &vault, user_id, "pin", "1234")
        .await
        .expect("pin");
    let enrollment = create_enrollment(
        &fx.enrollments,
        &fx.users,
        &fx.credentials,
        &fx.devices,
        user_id,
        credential.id,
        fx.device_id,
    )
    .await
    .expect("enrollment");
    enrollment.id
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
async fn plan_pin_is_idempotent_and_does_not_complete_enrollment() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let enrollment_id = enroll_pin(&fx, fx.user_id).await;
        let before = get_enrollment(&fx.enrollments, enrollment_id)
            .await
            .expect("enrollment");
        assert_eq!(before.status, EnrollmentStatus::Pending);
        let now = Utc::now();

        let first = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        assert_eq!(first.created.len(), 1);
        assert_eq!(first.created[0].operation, SET_USER);
        assert!(first.created[0].enrollment_id.is_none());
        assert!(first
            .created
            .iter()
            .all(|job| job.operation != SET_PIN && job.operation != "enrolluser"));

        let second = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("second plan");
        assert!(second.created.is_empty());
        assert!(second.already_present >= 1);
        let pending = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_PENDING, 10)
            .await
            .expect("jobs");
        assert_eq!(pending.len(), 1);

        let after = get_enrollment(&fx.enrollments, enrollment_id)
            .await
            .expect("after");
        assert_eq!(after.status, EnrollmentStatus::Pending);
        assert_eq!(after.updated_at, before.updated_at);

        let claimed = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("claim");
        fx.jobs
            .record_success(claimed[0].id, claimed[0].claim_generation, now)
            .await
            .expect("success")
            .expect("row");
        let with_pin = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("pin plan");
        assert_eq!(with_pin.created.len(), 1);
        assert_eq!(with_pin.created[0].operation, SET_PIN);
        assert_eq!(with_pin.created[0].enrollment_id, Some(enrollment_id));
        let still = get_enrollment(&fx.enrollments, enrollment_id)
            .await
            .expect("still pending");
        assert_eq!(still.status, EnrollmentStatus::Pending);

        let repeated = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("repeat");
        assert!(repeated.created.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_provisioned_user_gets_pin_without_another_set_user() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let enrollment_id = enroll_pin(&fx, fx.user_id).await;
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
        .expect("plan");
        assert_eq!(report.created.len(), 1);
        assert_eq!(report.created[0].operation, SET_PIN);
        assert_eq!(report.created[0].enrollment_id, Some(enrollment_id));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_card_does_not_queue_an_unverified_credential_operation() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let vault = test_vault();
        let card = create_credential(
            &fx.credentials,
            &fx.users,
            &vault,
            fx.user_id,
            "card",
            &format!("CARD-{}", Uuid::new_v4()),
        )
        .await
        .expect("card");
        let enrollment = create_enrollment(
            &fx.enrollments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            fx.user_id,
            card.id,
            fx.device_id,
        )
        .await
        .expect("enrollment");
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
        .expect("plan");
        assert_eq!(report.created.len(), 1);
        assert_eq!(report.created[0].operation, SET_USER);
        assert!(report.skipped.iter().any(|skip| {
            skip.enrollment_id == enrollment.id && skip.code == SKIP_CREDENTIAL_UNSUPPORTED
        }));
        let jobs = fx
            .jobs
            .find_for_device_users(fx.device_id, &[fx.user_id])
            .await
            .expect("jobs");
        assert!(jobs.iter().all(|job| job.operation == SET_USER));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_skips_invalid_assignments_without_jobs() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let vault = test_vault();
        let now = Utc::now();

        let inactive_user = create_user(&fx.users, &format!("Inactive {}", Uuid::new_v4()))
            .await
            .expect("inactive user");
        db.track_user(inactive_user.id);
        let inactive_user_enrollment = enroll_pin(&fx, inactive_user.id).await;
        deactivate_user(&fx.users, inactive_user.id)
            .await
            .expect("deactivate user");

        let inactive_credential_user =
            create_user(&fx.users, &format!("Inactive card {}", Uuid::new_v4()))
                .await
                .expect("user");
        db.track_user(inactive_credential_user.id);
        let credential = create_credential(
            &fx.credentials,
            &fx.users,
            &vault,
            inactive_credential_user.id,
            "pin",
            "4321",
        )
        .await
        .expect("pin");
        let inactive_credential_enrollment = create_enrollment(
            &fx.enrollments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            inactive_credential_user.id,
            credential.id,
            fx.device_id,
        )
        .await
        .expect("enrollment");
        deactivate_credential(&fx.credentials, credential.id)
            .await
            .expect("deactivate credential");

        let cancelled_user = create_user(&fx.users, &format!("Cancelled {}", Uuid::new_v4()))
            .await
            .expect("cancelled user");
        db.track_user(cancelled_user.id);
        let cancelled = enroll_pin(&fx, cancelled_user.id).await;
        cancel_enrollment(&fx.enrollments, cancelled)
            .await
            .expect("cancel");

        let owner = create_user(&fx.users, &format!("Owner {}", Uuid::new_v4()))
            .await
            .expect("owner");
        db.track_user(owner.id);
        let owned = create_credential(&fx.credentials, &fx.users, &vault, owner.id, "pin", "9999")
            .await
            .expect("owned pin");
        let other = create_user(&fx.users, &format!("Other {}", Uuid::new_v4()))
            .await
            .expect("other");
        db.track_user(other.id);
        let mismatched_id = Uuid::new_v4();
        fx.enrollments
            .insert(&EnrollmentWriteRecord {
                id: mismatched_id,
                user_id: other.id,
                credential_id: owned.id,
                device_id: fx.device_id,
                status: "pending".into(),
                cancelled_at: None,
                revoked_at: None,
                activated_at: None,
                identifier_digest: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("mismatched enrollment");

        let report = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        assert!(report.created.is_empty());
        assert!(report.skipped.iter().any(|skip| {
            skip.enrollment_id == inactive_user_enrollment && skip.code == SKIP_USER_INACTIVE
        }));
        assert!(report.skipped.iter().any(|skip| {
            skip.enrollment_id == inactive_credential_enrollment.id
                && skip.code == SKIP_CREDENTIAL_INACTIVE
        }));
        assert!(report.skipped.iter().any(|skip| {
            skip.enrollment_id == mismatched_id && skip.code == SKIP_CREDENTIAL_OWNERSHIP
        }));
        assert!(report
            .skipped
            .iter()
            .all(|skip| skip.enrollment_id != cancelled));
        let jobs = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_PENDING, 20)
            .await
            .expect("jobs");
        assert!(jobs.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_does_not_replace_a_failed_job() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let _enrollment = enroll_pin(&fx, fx.user_id).await;
        let now = Utc::now();
        let first = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        let claimed = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("claim");
        assert_eq!(claimed[0].id, first.created[0].id);
        fx.jobs
            .record_failure(
                claimed[0].id,
                claimed[0].claim_generation,
                now,
                "MATRIX_AUTH_FAILED",
            )
            .await
            .expect("fail")
            .expect("failed");
        let again = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("again");
        assert!(again.created.is_empty());
        let failed = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_FAILED, 10)
            .await
            .expect("failed rows");
        assert_eq!(failed.len(), 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_inactive_device_creates_nothing() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let _enrollment = enroll_pin(&fx, fx.user_id).await;
        deactivate_device(&fx.devices, fx.device_id)
            .await
            .expect("deactivate");
        let error = plan_device(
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
        .expect_err("inactive");
        assert_eq!(error, PlanError::DeviceInactive);
        let jobs = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_PENDING, 10)
            .await
            .expect("jobs");
        assert!(jobs.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_two_hundred_one_pin_assignments_are_not_capped() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let vault = test_vault();
        for index in 0..201 {
            let user = create_user(&fx.users, &format!("Bulk {index} {}", Uuid::new_v4()))
                .await
                .expect("user");
            db.track_user(user.id);
            let credential =
                create_credential(&fx.credentials, &fx.users, &vault, user.id, "pin", "1234")
                    .await
                    .expect("pin");
            create_enrollment(
                &fx.enrollments,
                &fx.users,
                &fx.credentials,
                &fx.devices,
                user.id,
                credential.id,
                fx.device_id,
            )
            .await
            .expect("enrollment");
        }
        let now = Utc::now();
        let report = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        assert_eq!(report.created.len(), 201);
        assert!(report.created.iter().all(|job| job.operation == SET_USER));
        let again = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("again");
        assert!(again.created.is_empty());
        assert_eq!(again.already_present, 201);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_assigned_user_creates_one_set_user_job() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        assign(&fx, fx.user_id).await;
        let now = Utc::now();
        let report = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        assert_eq!(report.created.len(), 1);
        assert_eq!(report.created[0].user_id, fx.user_id);
        assert_eq!(report.created[0].operation, SET_USER);
        assert!(report.created[0].enrollment_id.is_none());
        assert!(fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_provisioned_assignment_does_not_queue_set_user() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        assign(&fx, fx.user_id).await;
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
        .expect("plan");
        assert!(report.created.is_empty());
        let jobs = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_PENDING, 10)
            .await
            .expect("jobs");
        assert!(jobs.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_repeated_assignment_does_not_duplicate_the_active_job() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        assign(&fx, fx.user_id).await;
        let now = Utc::now();
        let first = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        assert_eq!(first.created.len(), 1);
        let second = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("repeat");
        assert!(second.created.is_empty());
        assert_eq!(second.already_present, 1);
        let pending = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_PENDING, 10)
            .await
            .expect("jobs");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].operation, SET_USER);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_assignment_and_enrollment_share_one_set_user() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        assign(&fx, fx.user_id).await;
        let _enrollment = enroll_pin(&fx, fx.user_id).await;
        let now = Utc::now();
        let report = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        assert_eq!(report.created.len(), 1);
        assert_eq!(report.created[0].operation, SET_USER);
        assert!(report.created[0].enrollment_id.is_none());
        assert!(report.created.iter().all(|job| job.operation != SET_PIN));
        let again = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("repeat");
        assert!(again.created.is_empty());
        let pending = fx
            .jobs
            .find_for_device_users(fx.device_id, &[fx.user_id])
            .await
            .expect("jobs");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].operation, SET_USER);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_enrollment_without_assignment_stays_enrollment_work() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let enrollment_id = enroll_pin(&fx, fx.user_id).await;
        assert!(!fx
            .assignments
            .contains_pair(fx.user_id, fx.device_id)
            .await
            .expect("assignment"));
        let now = Utc::now();
        let report = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        assert_eq!(report.created.len(), 1);
        assert_eq!(report.created[0].operation, SET_USER);
        assert!(report.created[0].enrollment_id.is_none());
        let enrollment = get_enrollment(&fx.enrollments, enrollment_id)
            .await
            .expect("enrollment");
        assert_eq!(enrollment.status, EnrollmentStatus::Pending);
        let again = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("repeat");
        assert!(again.created.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_inactive_assignment_creates_nothing() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        let inactive = create_user(&fx.users, &format!("Inactive {}", Uuid::new_v4()))
            .await
            .expect("user");
        db.track_user(inactive.id);
        assign(&fx, inactive.id).await;
        deactivate_user(&fx.users, inactive.id)
            .await
            .expect("deactivate");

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
        .expect("plan");
        assert!(report.created.is_empty());

        assign(&fx, fx.user_id).await;
        deactivate_device(&fx.devices, fx.device_id)
            .await
            .expect("deactivate device");
        let error = plan_device(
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
        .expect_err("inactive device");
        assert_eq!(error, PlanError::DeviceInactive);
        let jobs = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_PENDING, 10)
            .await
            .expect("jobs");
        assert!(jobs.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_assigned_pin_still_waits_for_confirmed_provisioning() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        assign(&fx, fx.user_id).await;
        let enrollment_id = enroll_pin(&fx, fx.user_id).await;
        let now = Utc::now();
        let first = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        assert_eq!(first.created.len(), 1);
        assert_eq!(first.created[0].operation, SET_USER);
        assert!(first.created.iter().all(|job| job.operation != SET_PIN));

        let claimed = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("claim");
        let while_claimed = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("claimed");
        assert!(while_claimed.created.is_empty());
        fx.jobs
            .record_success(claimed[0].id, claimed[0].claim_generation, now)
            .await
            .expect("success")
            .expect("row");
        let with_pin = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("pin");
        assert_eq!(with_pin.created.len(), 1);
        assert_eq!(with_pin.created[0].operation, SET_PIN);
        assert_eq!(with_pin.created[0].enrollment_id, Some(enrollment_id));
        assert!(fx
            .device_users
            .find_by_user_and_device(fx.user_id, fx.device_id)
            .await
            .expect("mapping")
            .is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_failed_assignment_job_is_left_in_place() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        assign(&fx, fx.user_id).await;
        let now = Utc::now();
        let first = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        let claimed = fx
            .jobs
            .claim_eligible(Some(fx.device_id), now, 1)
            .await
            .expect("claim");
        assert_eq!(claimed[0].id, first.created[0].id);
        fx.jobs
            .record_failure(
                claimed[0].id,
                claimed[0].claim_generation,
                now,
                "MATRIX_AUTH_FAILED",
            )
            .await
            .expect("fail")
            .expect("failed");
        let again = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("again");
        assert!(again.created.is_empty());
        let failed = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_FAILED, 10)
            .await
            .expect("failed rows");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].operation, SET_USER);
        let pending = fx
            .jobs
            .find_by_device_and_status(fx.device_id, STATUS_PENDING, 10)
            .await
            .expect("pending");
        assert!(pending.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running PostgreSQL instance"]
async fn plan_two_hundred_one_assignments_are_not_capped() {
    run_isolated_test(|db| async move {
        let fx = setup(&db).await;
        for index in 0..201 {
            let user = create_user(&fx.users, &format!("Assigned {index} {}", Uuid::new_v4()))
                .await
                .expect("user");
            db.track_user(user.id);
            assign(&fx, user.id).await;
        }
        let now = Utc::now();
        let report = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("plan");
        assert_eq!(report.created.len(), 201);
        assert!(report
            .created
            .iter()
            .all(|job| { job.operation == SET_USER && job.enrollment_id.is_none() }));
        let again = plan_device(
            &fx.enrollments,
            &fx.assignments,
            &fx.users,
            &fx.credentials,
            &fx.devices,
            &fx.device_users,
            &fx.jobs,
            fx.device_id,
            now,
        )
        .await
        .expect("again");
        assert!(again.created.is_empty());
        assert_eq!(again.already_present, 201);
    })
    .await;
}
