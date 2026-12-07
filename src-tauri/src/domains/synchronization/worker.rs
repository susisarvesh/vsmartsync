//! Durable synchronization worker.
//!
//! Claims due jobs, calls the Matrix adapter, then records the outcome.
//! Database transactions finish before device HTTP starts. Completion always
//! presents the claim generation returned by the claim.
//!
//! `set_user` and `set_pin` use `users?action=set`. That action writes the same
//! documented fields again, so a timeout or dropped connection is retried until
//! the attempt limit. The job is not marked succeeded, and `provisioned_at` is
//! not set, until the adapter returns success (`Response-Code=0`). There is no
//! verified read-back in this slice.
//!
//! Authentication failures are permanent on the first attempt. Repeating a
//! rejected password does not repair the device account.
//!
//! `delete_user` is not sent. Deletion semantics are still unverified for this
//! queue, so the job fails with `SYNC_OPERATION_UNSUPPORTED` instead of being
//! reported as success.
//!
//! If `users.deletion_started_at` is set after the claim and before the device
//! call, the claim is returned and Matrix is not called. The worker then
//! acquires the provision lease in its own transaction and commits before the
//! request. After that commit, deletion can still set the marker before the
//! request reaches the device. A request that has already entered the HTTP
//! call is not cancelled, and the lease expiry does not cancel it either.
//! One `set_user` or `set_pin` call is one unauthenticated request plus at
//! most two authentication follow-ups. Each attempt is bounded by the
//! 30-second request timeout, so the call returns within 90 seconds. The
//! 120-second provision lease is acquired immediately before that call and
//! is not renewed. A request already in flight when the lease expires is not
//! cancelled, and renewing afterward cannot stop another operation from
//! acquiring the next generation. Success and `provisioned_at` are written
//! in the same transaction that locks this provision generation. A newer
//! generation is not released and does not receive that write.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{watch, Barrier};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::common::{SecretError, SecretVault};
use crate::database::models::SyncJobRecord;
use crate::database::repositories::{
    CredentialRepository, DeviceCallPermit, DeviceRepository, DeviceUserRepository,
    EnrollmentRepository, MatrixOperation, MatrixOperationLeaseError, SyncJobRepository,
    UserRepository, DELETE_USER, SET_PIN, SET_USER,
};
use crate::database::{DatabaseError, DatabaseRuntime, DbPool};
use crate::domains::credentials::{CredentialStatus, CredentialType};
use crate::domains::device_users::{self, DeviceUserError};
use crate::domains::devices::DeviceStatus;
use crate::domains::enrollments::{DeviceEnrollmentGate, EnrollmentStatus};
use crate::domains::users::UserStatus;
use crate::matrix::{MatrixAdapter, MatrixAdapterError, SetPinParams, SetUserParams};

use super::{matrix_display_name, SyncWorkerConfig};

pub const SYNC_OPERATION_UNSUPPORTED: &str = "SYNC_OPERATION_UNSUPPORTED";
pub const SYNC_USER_NOT_PROVISIONED: &str = "SYNC_USER_NOT_PROVISIONED";
pub const SYNC_ENROLLMENT_REQUIRED: &str = "SYNC_ENROLLMENT_REQUIRED";
pub const SYNC_ENROLLMENT_MISMATCH: &str = "SYNC_ENROLLMENT_MISMATCH";
pub const SYNC_ENROLLMENT_NOT_DESIRED: &str = "SYNC_ENROLLMENT_NOT_DESIRED";
pub const SYNC_USER_INVALID: &str = "SYNC_USER_INVALID";
pub const USER_DELETION_IN_PROGRESS: &str = "USER_DELETION_IN_PROGRESS";

const USER_NOT_FOUND: &str = "USER_NOT_FOUND";
const USER_INACTIVE: &str = "USER_INACTIVE";
const DEVICE_NOT_FOUND: &str = "DEVICE_NOT_FOUND";
const DEVICE_INACTIVE: &str = "DEVICE_INACTIVE";
const DEVICE_INVALID_PORT: &str = "DEVICE_INVALID_PORT";
const DEVICE_SECRET_UNAVAILABLE: &str = "DEVICE_SECRET_UNAVAILABLE";
const DEVICE_SECRET_CORRUPT: &str = "DEVICE_SECRET_CORRUPT";
const CREDENTIAL_MISSING: &str = "CREDENTIAL_MISSING";
const CREDENTIAL_INACTIVE: &str = "CREDENTIAL_INACTIVE";
const CREDENTIAL_OWNERSHIP: &str = "CREDENTIAL_OWNERSHIP";
const CREDENTIAL_SYNC_UNSUPPORTED: &str = "CREDENTIAL_SYNC_UNSUPPORTED";
const CREDENTIAL_SECRET_UNAVAILABLE: &str = "CREDENTIAL_SECRET_UNAVAILABLE";
const CREDENTIAL_SECRET_CORRUPT: &str = "CREDENTIAL_SECRET_CORRUPT";
const DATABASE_UNAVAILABLE: &str = "DATABASE_UNAVAILABLE";
const DEVICE_USER_NOT_FOUND: &str = "DEVICE_USER_NOT_FOUND";
const DEVICE_USER_SEQUENCE_EXHAUSTED: &str = "DEVICE_USER_SEQUENCE_EXHAUSTED";

#[derive(Clone)]
pub struct SyncContext {
    pub jobs: SyncJobRepository,
    pub users: UserRepository,
    pub devices: DeviceRepository,
    pub device_users: DeviceUserRepository,
    pub credentials: CredentialRepository,
    pub enrollments: EnrollmentRepository,
    pub vault: Arc<SecretVault>,
    pub matrix: MatrixAdapter,
    pub gate: DeviceEnrollmentGate,
    pub config: SyncWorkerConfig,
    /// `None` claims every device. Tests set the devices they created.
    pub only_devices: Option<Vec<Uuid>>,
    /// Pauses the pre-HTTP check. Production leaves this empty.
    pub device_call_gate: Option<DeviceCallGate>,
}

pub struct WorkerPass {
    pub recovered: i64,
    pub claimed: usize,
}

/// Holds the shutdown signal for the life of the process.
#[derive(Clone)]
pub struct SyncShutdown {
    notify: watch::Sender<bool>,
}

impl SyncShutdown {
    pub fn request(&self) {
        let _ = self.notify.send(true);
    }
}

pub fn shutdown_channel() -> (SyncShutdown, watch::Receiver<bool>) {
    let (notify, receiver) = watch::channel(false);
    (SyncShutdown { notify }, receiver)
}

/// Runs until shutdown. A missing database or vault waits and tries again.
pub async fn run_sync_worker(
    runtime: DatabaseRuntime,
    gate: DeviceEnrollmentGate,
    matrix: MatrixAdapter,
    config: SyncWorkerConfig,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut vault = None;
    loop {
        if shutdown_requested(&shutdown) {
            break;
        }
        if vault.is_none() {
            match SecretVault::open() {
                Ok(opened) => vault = Some(Arc::new(opened)),
                Err(error) => {
                    tracing::error!(error = %error, "sync worker vault is unavailable");
                    if !sleep_or_stop(&mut shutdown, config.idle()).await {
                        break;
                    }
                    continue;
                }
            }
        }
        let Some(opened) = vault.clone() else {
            continue;
        };
        let Some(pool) = runtime.pool() else {
            if !sleep_or_stop(&mut shutdown, config.idle()).await {
                break;
            }
            continue;
        };
        let ctx = context_from_pool(pool, opened, matrix.clone(), gate.clone(), config);
        let pass = run_once(&ctx, &shutdown).await;
        if shutdown_requested(&shutdown) {
            break;
        }
        if pass.claimed == 0 && !sleep_or_stop(&mut shutdown, config.idle()).await {
            break;
        }
    }
    tracing::info!("sync worker stopped");
}

pub async fn run_until_shutdown(ctx: SyncContext, mut shutdown: watch::Receiver<bool>) {
    loop {
        if shutdown_requested(&shutdown) {
            break;
        }
        let pass = run_once(&ctx, &shutdown).await;
        if shutdown_requested(&shutdown) {
            break;
        }
        if pass.claimed == 0 && !sleep_or_stop(&mut shutdown, ctx.config.idle()).await {
            break;
        }
    }
}

pub async fn run_once(ctx: &SyncContext, shutdown: &watch::Receiver<bool>) -> WorkerPass {
    if shutdown_requested(shutdown) {
        return WorkerPass {
            recovered: 0,
            claimed: 0,
        };
    }
    let now = Utc::now();
    let recovered = match ctx
        .jobs
        .recover_expired_claims(
            ctx.config.expired_before(now),
            now,
            ctx.only_devices.as_deref(),
        )
        .await
    {
        Ok(count) => count,
        Err(error) => {
            tracing::error!(error = %error, "sync claim recovery failed");
            return WorkerPass {
                recovered: 0,
                claimed: 0,
            };
        }
    };
    if shutdown_requested(shutdown) {
        return WorkerPass {
            recovered,
            claimed: 0,
        };
    }
    let claimed = match ctx
        .jobs
        .claim_due_per_device(
            now,
            i64::try_from(ctx.config.concurrency()).unwrap_or(1),
            ctx.only_devices.as_deref(),
        )
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::error!(error = %error, "sync claim failed");
            return WorkerPass {
                recovered,
                claimed: 0,
            };
        }
    };
    let count = claimed.len();
    let mut tasks = JoinSet::new();
    for job in claimed {
        if shutdown_requested(shutdown) {
            break;
        }
        let ctx = ctx.clone();
        let shutdown = shutdown.clone();
        tasks.spawn(async move {
            run_job(ctx, job, shutdown).await;
        });
    }
    while let Some(joined) = tasks.join_next().await {
        if let Err(error) = joined {
            tracing::error!(error = %error, "sync job task stopped");
        }
    }
    WorkerPass {
        recovered,
        claimed: count,
    }
}

fn context_from_pool(
    pool: DbPool,
    vault: Arc<SecretVault>,
    matrix: MatrixAdapter,
    gate: DeviceEnrollmentGate,
    config: SyncWorkerConfig,
) -> SyncContext {
    SyncContext {
        jobs: SyncJobRepository::new(pool.clone()),
        users: UserRepository::new(pool.clone()),
        devices: DeviceRepository::new(pool.clone()),
        device_users: DeviceUserRepository::new(pool.clone()),
        credentials: CredentialRepository::new(pool.clone()),
        enrollments: EnrollmentRepository::new(pool),
        vault,
        matrix,
        gate,
        config,
        only_devices: None,
        device_call_gate: None,
    }
}

/// Two-party pauses around the pre-HTTP authorization transaction.
///
/// The worker and the test each wait on the arrived barrier, the test acts,
/// then both wait on the release barrier. This is not a lease and it is not
/// held during HTTP.
#[derive(Clone)]
pub struct DeviceCallGate {
    before_arrived: Arc<Barrier>,
    before_release: Arc<Barrier>,
    locked_arrived: Arc<Barrier>,
    locked_release: Arc<Barrier>,
    committed_arrived: Arc<Barrier>,
    committed_release: Arc<Barrier>,
    finished_arrived: Arc<Barrier>,
    finished_release: Arc<Barrier>,
    fail_completion_read: Arc<AtomicBool>,
}

impl DeviceCallGate {
    pub fn new() -> Self {
        Self {
            before_arrived: Arc::new(Barrier::new(2)),
            before_release: Arc::new(Barrier::new(2)),
            locked_arrived: Arc::new(Barrier::new(2)),
            locked_release: Arc::new(Barrier::new(2)),
            committed_arrived: Arc::new(Barrier::new(2)),
            committed_release: Arc::new(Barrier::new(2)),
            finished_arrived: Arc::new(Barrier::new(2)),
            finished_release: Arc::new(Barrier::new(2)),
            fail_completion_read: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn fail_completion_read(&self) {
        self.fail_completion_read.store(true, Ordering::Relaxed);
    }

    fn completion_read_fails(&self) -> bool {
        self.fail_completion_read.load(Ordering::Relaxed)
    }

    pub async fn arrive_before(&self) {
        self.before_arrived.wait().await;
    }

    pub async fn release_before(&self) {
        self.before_release.wait().await;
    }

    pub async fn arrive_locked(&self) {
        self.locked_arrived.wait().await;
    }

    pub async fn release_locked(&self) {
        self.locked_release.wait().await;
    }

    pub async fn arrive_committed(&self) {
        self.committed_arrived.wait().await;
    }

    pub async fn release_committed(&self) {
        self.committed_release.wait().await;
    }

    pub async fn arrive_finished(&self) {
        self.finished_arrived.wait().await;
    }

    pub async fn release_finished(&self) {
        self.finished_release.wait().await;
    }
}

async fn run_job(ctx: SyncContext, job: SyncJobRecord, mut shutdown: watch::Receiver<bool>) {
    if ctx.gate.is_busy(job.device_id) {
        let now = Utc::now();
        let next = now + chrono_delay(ctx.config.initial_backoff());
        match ctx
            .jobs
            .return_unstarted_claim(job.id, job.claim_generation, now, next)
            .await
        {
            Ok(_) => {
                tracing::info!(
                    job_id = %job.id,
                    device_id = %job.device_id,
                    "sync job deferred because the device is enrolling"
                );
            }
            Err(error) => {
                tracing::error!(error = %error, job_id = %job.id, "sync job defer failed");
            }
        }
        return;
    }
    if defer_claimed_deletion(&ctx, &job).await {
        return;
    }

    let step = prepare(&ctx, &job).await;
    match step {
        Step::Leave => {}
        Step::Finish(effect) => finish(&ctx, &job, effect).await,
        Step::Http(call) => {
            if shutdown_requested(&shutdown) {
                tracing::info!(job_id = %job.id, "sync job left claimed after shutdown");
                return;
            }
            let Some(lease_generation) = authorize_device_call(&ctx, &job).await else {
                return;
            };
            let attempt = job.attempt_count;
            let http = perform(ctx.matrix.clone(), call);
            tokio::select! {
                result = http => {
                    apply_http(&ctx, &job, attempt, lease_generation, result).await
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || shutdown_requested(&shutdown) {
                        release_provision_lease(&ctx, &job, lease_generation).await;
                        tracing::info!(
                            job_id = %job.id,
                            "sync job left claimed after shutdown"
                        );
                    }
                }
            }
        }
    }
}

enum Step {
    Leave,
    Finish(Effect),
    Http(HttpCall),
}

#[derive(Debug)]
enum Effect {
    Retry(&'static str),
    Fail(&'static str),
}

enum HttpCall {
    SetUser {
        host: String,
        port: u16,
        username: String,
        password: String,
        params: SetUserParams,
        mapping_id: Uuid,
    },
    SetPin {
        host: String,
        port: u16,
        username: String,
        password: String,
        matrix_user_id: String,
        pin: String,
    },
}

enum HttpOk {
    User { mapping_id: Uuid },
    Pin,
}

async fn prepare(ctx: &SyncContext, job: &SyncJobRecord) -> Step {
    if job.operation == DELETE_USER || (job.operation != SET_USER && job.operation != SET_PIN) {
        return Step::Finish(Effect::Fail(SYNC_OPERATION_UNSUPPORTED));
    }
    if job.operation == SET_PIN && job.enrollment_id.is_none() {
        return Step::Finish(Effect::Fail(SYNC_ENROLLMENT_REQUIRED));
    }
    let device = match ctx.devices.find_by_id(job.device_id).await {
        Ok(Some(device)) => device,
        Ok(None) => return Step::Finish(Effect::Fail(DEVICE_NOT_FOUND)),
        Err(error) => return leave(error),
    };
    if DeviceStatus::parse(&device.status).ok() != Some(DeviceStatus::Active) {
        return Step::Finish(Effect::Retry(DEVICE_INACTIVE));
    }
    let Ok(port) = u16::try_from(device.port) else {
        return Step::Finish(Effect::Fail(DEVICE_INVALID_PORT));
    };
    let password = match ctx.vault.decrypt(&device.password_ciphertext) {
        Ok(password) => password,
        Err(SecretError::Unavailable) => {
            return Step::Finish(Effect::Retry(DEVICE_SECRET_UNAVAILABLE))
        }
        Err(SecretError::Corrupt) => return Step::Finish(Effect::Fail(DEVICE_SECRET_CORRUPT)),
    };
    let user = match ctx.users.find_by_id(job.user_id).await {
        Ok(Some(user)) => user,
        Ok(None) => return Step::Finish(Effect::Fail(USER_NOT_FOUND)),
        Err(error) => return leave(error),
    };
    let active = match UserStatus::parse(&user.status) {
        Ok(UserStatus::Active) => true,
        Ok(UserStatus::Inactive) => return Step::Finish(Effect::Fail(USER_INACTIVE)),
        Err(_) => return Step::Finish(Effect::Fail(SYNC_USER_INVALID)),
    };

    if job.operation == SET_PIN {
        return prepare_pin(ctx, job, device.host, port, device.username, password).await;
    }

    let mapping = match device_users::ensure_known_mapping(
        &ctx.device_users,
        job.user_id,
        job.device_id,
        user.matrix_user_id.as_deref(),
        user.reference_id,
    )
    .await
    {
        Ok(mapping) => mapping,
        Err(error) => return Step::Finish(map_device_user(error)),
    };
    let Ok(ref_user_id) = u32::try_from(mapping.matrix_ref_user_id) else {
        return Step::Finish(Effect::Fail("MATRIX_INVALID_ARGUMENT"));
    };
    if ref_user_id > 99_999_999 {
        return Step::Finish(Effect::Fail("MATRIX_INVALID_ARGUMENT"));
    }
    Step::Http(HttpCall::SetUser {
        host: device.host,
        port,
        username: device.username,
        password,
        params: SetUserParams {
            user_id: mapping.matrix_user_id,
            ref_user_id,
            name: matrix_display_name(&user.username),
            user_active: Some(active),
            enable_fr: None,
        },
        mapping_id: mapping.id,
    })
}

async fn prepare_pin(
    ctx: &SyncContext,
    job: &SyncJobRecord,
    host: String,
    port: u16,
    username: String,
    password: String,
) -> Step {
    let Some(enrollment_id) = job.enrollment_id else {
        return Step::Finish(Effect::Fail(SYNC_ENROLLMENT_REQUIRED));
    };
    let enrollment = match ctx.enrollments.find_by_id(enrollment_id).await {
        Ok(Some(enrollment)) => enrollment,
        Ok(None) => return Step::Finish(Effect::Fail(SYNC_ENROLLMENT_REQUIRED)),
        Err(error) => return leave(error),
    };
    if enrollment.user_id != job.user_id || enrollment.device_id != job.device_id {
        return Step::Finish(Effect::Fail(SYNC_ENROLLMENT_MISMATCH));
    }
    let desired = matches!(
        EnrollmentStatus::parse(&enrollment.status),
        Ok(EnrollmentStatus::Pending | EnrollmentStatus::Active)
    );
    if !desired {
        return Step::Finish(Effect::Fail(SYNC_ENROLLMENT_NOT_DESIRED));
    }
    let credential = match ctx.credentials.find_by_id(enrollment.credential_id).await {
        Ok(Some(credential)) => credential,
        Ok(None) => return Step::Finish(Effect::Fail(CREDENTIAL_MISSING)),
        Err(error) => return leave(error),
    };
    if credential.user_id != job.user_id {
        return Step::Finish(Effect::Fail(CREDENTIAL_OWNERSHIP));
    }
    if CredentialStatus::parse(&credential.status).ok() != Some(CredentialStatus::Active) {
        return Step::Finish(Effect::Fail(CREDENTIAL_INACTIVE));
    }
    if CredentialType::parse(&credential.credential_type).ok() != Some(CredentialType::Pin) {
        return Step::Finish(Effect::Fail(CREDENTIAL_SYNC_UNSUPPORTED));
    }
    let mapping = match ctx
        .device_users
        .find_by_user_and_device(job.user_id, job.device_id)
        .await
    {
        Ok(Some(mapping)) => mapping,
        Ok(None) => return Step::Finish(Effect::Retry(SYNC_USER_NOT_PROVISIONED)),
        Err(error) => return leave(error),
    };
    if mapping.provisioned_at.is_none() {
        return Step::Finish(Effect::Retry(SYNC_USER_NOT_PROVISIONED));
    }
    let ciphertext = match ctx.credentials.find_value_ciphertext(credential.id).await {
        Ok(Some(ciphertext)) => ciphertext,
        Ok(None) => return Step::Finish(Effect::Fail(CREDENTIAL_MISSING)),
        Err(error) => return leave(error),
    };
    let pin = match ctx.vault.decrypt(&ciphertext) {
        Ok(pin) => pin,
        Err(SecretError::Unavailable) => {
            return Step::Finish(Effect::Retry(CREDENTIAL_SECRET_UNAVAILABLE))
        }
        Err(SecretError::Corrupt) => return Step::Finish(Effect::Fail(CREDENTIAL_SECRET_CORRUPT)),
    };
    Step::Http(HttpCall::SetPin {
        host,
        port,
        username,
        password,
        matrix_user_id: mapping.matrix_user_id,
        pin,
    })
}

async fn perform(matrix: MatrixAdapter, call: HttpCall) -> Result<HttpOk, MatrixAdapterError> {
    match call {
        HttpCall::SetUser {
            host,
            port,
            username,
            password,
            params,
            mapping_id,
        } => {
            let result = matrix
                .set_user(&host, port, &username, &password, &params)
                .await;
            drop(password);
            result.map(|()| HttpOk::User { mapping_id })
        }
        HttpCall::SetPin {
            host,
            port,
            username,
            password,
            matrix_user_id,
            pin,
        } => {
            let result = matrix
                .set_pin(
                    &host,
                    port,
                    &username,
                    &password,
                    &SetPinParams {
                        user_id: matrix_user_id,
                        pin,
                    },
                )
                .await;
            drop(password);
            result.map(|()| HttpOk::Pin)
        }
    }
}

async fn apply_http(
    ctx: &SyncContext,
    job: &SyncJobRecord,
    attempt: i32,
    lease_generation: i64,
    result: Result<HttpOk, MatrixAdapterError>,
) {
    pause_for_test(ctx, DeviceCallPhase::Finished).await;
    if ctx
        .device_call_gate
        .as_ref()
        .is_some_and(DeviceCallGate::completion_read_fails)
    {
        tracing::error!(
            job_id = %job.id,
            "provision lease could not be read before completion"
        );
        return;
    }
    match result {
        Ok(HttpOk::Pin) => {
            if defer_finished_deletion(ctx, job).await {
                release_provision_lease(ctx, job, lease_generation).await;
                return;
            }
            match ctx
                .jobs
                .record_success_for_provision_lease(
                    job.user_id,
                    job.id,
                    job.claim_generation,
                    lease_generation,
                    Utc::now(),
                )
                .await
            {
                Ok(Some(_)) => {
                    tracing::info!(
                        job_id = %job.id,
                        device_id = %job.device_id,
                        operation = %job.operation,
                        claim_generation = job.claim_generation,
                        "sync job succeeded"
                    );
                    release_provision_lease(ctx, job, lease_generation).await;
                }
                Ok(None) => {
                    tracing::info!(
                        job_id = %job.id,
                        claim_generation = job.claim_generation,
                        "sync job completion ignored because the claim was superseded"
                    );
                    release_provision_lease(ctx, job, lease_generation).await;
                }
                Err(MatrixOperationLeaseError::Stale | MatrixOperationLeaseError::Inconsistent) => {
                    tracing::info!(
                        job_id = %job.id,
                        lease_generation,
                        "sync job completion skipped because the provision lease changed"
                    );
                }
                Err(error) => {
                    tracing::error!(
                        error = %error,
                        job_id = %job.id,
                        "sync job success was not recorded"
                    );
                    release_provision_lease(ctx, job, lease_generation).await;
                }
            }
        }
        Ok(HttpOk::User { mapping_id }) => {
            if defer_finished_deletion(ctx, job).await {
                release_provision_lease(ctx, job, lease_generation).await;
                return;
            }
            match ctx
                .device_users
                .complete_set_user_for_provision_lease(
                    job.user_id,
                    mapping_id,
                    job.id,
                    job.claim_generation,
                    lease_generation,
                    Utc::now(),
                )
                .await
            {
                Ok(true) => {
                    tracing::info!(
                        job_id = %job.id,
                        device_id = %job.device_id,
                        operation = %job.operation,
                        claim_generation = job.claim_generation,
                        "sync job succeeded"
                    );
                    release_provision_lease(ctx, job, lease_generation).await;
                }
                Ok(false) => {
                    tracing::info!(
                        job_id = %job.id,
                        claim_generation = job.claim_generation,
                        "sync job completion ignored because the claim was superseded"
                    );
                    release_provision_lease(ctx, job, lease_generation).await;
                }
                Err(MatrixOperationLeaseError::Stale | MatrixOperationLeaseError::Inconsistent) => {
                    tracing::info!(
                        job_id = %job.id,
                        lease_generation,
                        "sync job completion skipped because the provision lease changed"
                    );
                }
                Err(MatrixOperationLeaseError::NotFound) => {
                    finish(ctx, job, Effect::Fail(DEVICE_USER_NOT_FOUND)).await;
                    release_provision_lease(ctx, job, lease_generation).await;
                }
                Err(error) => {
                    tracing::error!(
                        error = %error,
                        job_id = %job.id,
                        "provisioned state was not recorded"
                    );
                    finish(ctx, job, Effect::Retry(DATABASE_UNAVAILABLE)).await;
                    release_provision_lease(ctx, job, lease_generation).await;
                }
            }
        }
        Err(error) => {
            finish(ctx, job, effect_of_matrix(&error, attempt, ctx.config)).await;
            release_provision_lease(ctx, job, lease_generation).await;
        }
    }
}

fn effect_of_matrix(error: &MatrixAdapterError, attempt: i32, config: SyncWorkerConfig) -> Effect {
    let (code, retryable) = match error {
        MatrixAdapterError::Timeout => ("MATRIX_TIMEOUT", true),
        MatrixAdapterError::Unreachable => ("MATRIX_UNREACHABLE", true),
        MatrixAdapterError::BadResponse => ("MATRIX_BAD_RESPONSE", true),
        MatrixAdapterError::AuthFailed => ("MATRIX_AUTH_FAILED", false),
        MatrixAdapterError::InvalidTarget => ("MATRIX_INVALID_TARGET", false),
        MatrixAdapterError::InvalidArgument => ("MATRIX_INVALID_ARGUMENT", false),
        MatrixAdapterError::ApiError { .. } => ("MATRIX_API_ERROR", false),
    };
    if retryable && u32::try_from(attempt).unwrap_or(u32::MAX) < config.max_attempts() {
        Effect::Retry(code)
    } else {
        Effect::Fail(code)
    }
}

async fn finish(ctx: &SyncContext, job: &SyncJobRecord, effect: Effect) {
    match effect {
        Effect::Retry(code) if keeps_waiting(code) => {
            record_retry(ctx, job, code, ctx.config.initial_backoff()).await
        }
        Effect::Retry(code) => {
            record_retry(ctx, job, code, backoff_for(job.attempt_count, ctx.config)).await
        }
        Effect::Fail(code) => record_failure(ctx, job, code).await,
    }
}

async fn record_retry(ctx: &SyncContext, job: &SyncJobRecord, code: &'static str, delay: Duration) {
    let now = Utc::now();
    let next = now + chrono_delay(delay);
    match ctx
        .jobs
        .record_retry(job.id, job.claim_generation, now, next, code)
        .await
    {
        Ok(Some(_)) => {
            tracing::info!(
                job_id = %job.id,
                device_id = %job.device_id,
                operation = %job.operation,
                code,
                claim_generation = job.claim_generation,
                "sync job scheduled for retry"
            );
        }
        Ok(None) => {
            tracing::info!(
                job_id = %job.id,
                claim_generation = job.claim_generation,
                "sync job retry ignored because the claim was superseded"
            );
        }
        Err(error) => {
            tracing::error!(error = %error, job_id = %job.id, "sync job retry was not recorded");
        }
    }
}

async fn record_failure(ctx: &SyncContext, job: &SyncJobRecord, code: &'static str) {
    let now = Utc::now();
    match ctx
        .jobs
        .record_failure(job.id, job.claim_generation, now, code)
        .await
    {
        Ok(Some(_)) => {
            tracing::warn!(
                job_id = %job.id,
                device_id = %job.device_id,
                operation = %job.operation,
                code,
                claim_generation = job.claim_generation,
                "sync job failed"
            );
        }
        Ok(None) => {
            tracing::info!(
                job_id = %job.id,
                claim_generation = job.claim_generation,
                "sync job failure ignored because the claim was superseded"
            );
        }
        Err(error) => {
            tracing::error!(error = %error, job_id = %job.id, "sync job failure was not recorded");
        }
    }
}

fn map_device_user(error: DeviceUserError) -> Effect {
    match error {
        DeviceUserError::Unavailable => Effect::Retry(DATABASE_UNAVAILABLE),
        DeviceUserError::NotFound => Effect::Fail(DEVICE_USER_NOT_FOUND),
        DeviceUserError::UserNotFound => Effect::Fail(USER_NOT_FOUND),
        DeviceUserError::DeviceNotFound => Effect::Fail(DEVICE_NOT_FOUND),
        DeviceUserError::Duplicate => Effect::Fail("DEVICE_USER_DUPLICATE"),
        DeviceUserError::SequenceExhausted => Effect::Fail(DEVICE_USER_SEQUENCE_EXHAUSTED),
    }
}

/// Lock the claim, then acquire the provision lease. Both commits finish
/// before HTTP. The returned generation is the lease this worker may finish.
///
/// A deletion marker or an unexpired lease returns the claim and does not
/// send. A database error leaves the claim in place and does not release a
/// lease this call did not acquire. After the lease commit, a later delete
/// can still set the marker before the request reaches the device.
async fn authorize_device_call(ctx: &SyncContext, job: &SyncJobRecord) -> Option<i64> {
    pause_for_test(ctx, DeviceCallPhase::BeforeLock).await;
    let now = Utc::now();
    let next = now + chrono_delay(ctx.config.initial_backoff());
    let gate = ctx.device_call_gate.clone();
    let permit = ctx
        .jobs
        .authorize_claimed_call(
            job.user_id,
            job.id,
            job.claim_generation,
            now,
            next,
            async move {
                if let Some(gate) = gate {
                    gate.arrive_locked().await;
                    gate.release_locked().await;
                }
            },
        )
        .await;
    let generation = match permit {
        Ok(DeviceCallPermit::Allowed) => acquire_provision_lease(ctx, job).await,
        Ok(DeviceCallPermit::Returned) => {
            tracing::info!(
                job_id = %job.id,
                device_id = %job.device_id,
                user_id = %job.user_id,
                "sync job returned because the user is being deleted"
            );
            None
        }
        Ok(DeviceCallPermit::UserMissing) => {
            record_failure(ctx, job, USER_NOT_FOUND).await;
            None
        }
        Ok(DeviceCallPermit::Superseded) => {
            tracing::info!(
                job_id = %job.id,
                claim_generation = job.claim_generation,
                "sync job device call skipped because the claim was superseded"
            );
            None
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                job_id = %job.id,
                "sync job device call was not authorized"
            );
            None
        }
    };
    pause_for_test(ctx, DeviceCallPhase::Committed).await;
    generation
}

async fn acquire_provision_lease(ctx: &SyncContext, job: &SyncJobRecord) -> Option<i64> {
    let now = Utc::now();
    let until = now + chrono_delay(ctx.config.lease());
    match ctx
        .users
        .acquire_matrix_operation(job.user_id, MatrixOperation::Provision, now, until)
        .await
    {
        Ok(lease) => Some(lease.generation),
        Err(MatrixOperationLeaseError::DeletionStarted | MatrixOperationLeaseError::Busy) => {
            let next = now + chrono_delay(ctx.config.initial_backoff());
            match ctx
                .jobs
                .return_unstarted_claim(job.id, job.claim_generation, now, next)
                .await
            {
                Ok(_) => {
                    tracing::info!(
                        job_id = %job.id,
                        device_id = %job.device_id,
                        user_id = %job.user_id,
                        "sync job returned because the provision lease was not acquired"
                    );
                }
                Err(error) => {
                    tracing::error!(
                        error = %error,
                        job_id = %job.id,
                        "sync job was not returned after the provision lease was refused"
                    );
                }
            }
            None
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                job_id = %job.id,
                "provision lease was not acquired"
            );
            None
        }
    }
}

async fn release_provision_lease(ctx: &SyncContext, job: &SyncJobRecord, lease_generation: i64) {
    match ctx
        .users
        .release_matrix_operation(job.user_id, MatrixOperation::Provision, lease_generation)
        .await
    {
        Ok(()) => {}
        Err(MatrixOperationLeaseError::Stale | MatrixOperationLeaseError::Inconsistent) => {
            tracing::info!(
                job_id = %job.id,
                lease_generation,
                "provision lease release left the current lease unchanged"
            );
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                job_id = %job.id,
                lease_generation,
                "provision lease release failed"
            );
        }
    }
}

enum DeviceCallPhase {
    BeforeLock,
    Committed,
    Finished,
}

async fn pause_for_test(ctx: &SyncContext, phase: DeviceCallPhase) {
    let Some(gate) = &ctx.device_call_gate else {
        return;
    };
    match phase {
        DeviceCallPhase::BeforeLock => {
            gate.arrive_before().await;
            gate.release_before().await;
        }
        DeviceCallPhase::Committed => {
            gate.arrive_committed().await;
            gate.release_committed().await;
        }
        DeviceCallPhase::Finished => {
            gate.arrive_finished().await;
            gate.release_finished().await;
        }
    }
}

/// The claim has not called Matrix. Put it back when the person is being deleted.
///
/// Returns whether the job was deferred. A database error leaves the claim in
/// place so recovery can run the check again. This does not cancel a device
/// call that has already started.
async fn defer_claimed_deletion(ctx: &SyncContext, job: &SyncJobRecord) -> bool {
    match deletion_in_progress(ctx, job).await {
        Ok(false) => false,
        Ok(true) => {
            let now = Utc::now();
            let next = now + chrono_delay(ctx.config.initial_backoff());
            match ctx
                .jobs
                .return_unstarted_claim(job.id, job.claim_generation, now, next)
                .await
            {
                Ok(_) => {
                    tracing::info!(
                        job_id = %job.id,
                        device_id = %job.device_id,
                        user_id = %job.user_id,
                        "sync job returned because the user is being deleted"
                    );
                }
                Err(error) => {
                    tracing::error!(
                        error = %error,
                        job_id = %job.id,
                        "sync job was not returned after deletion started"
                    );
                }
            }
            true
        }
        Err(error) => {
            tracing::error!(error = %error, job_id = %job.id, "deletion marker lookup failed");
            true
        }
    }
}

/// The device call already returned. Do not record success or provision the
/// mapping while the marker is set. The HTTP request itself is not undone.
async fn defer_finished_deletion(ctx: &SyncContext, job: &SyncJobRecord) -> bool {
    match deletion_in_progress(ctx, job).await {
        Ok(false) => false,
        Ok(true) => {
            finish(ctx, job, Effect::Retry(USER_DELETION_IN_PROGRESS)).await;
            true
        }
        Err(error) => {
            tracing::error!(error = %error, job_id = %job.id, "deletion marker lookup failed");
            finish(ctx, job, Effect::Retry(DATABASE_UNAVAILABLE)).await;
            true
        }
    }
}

async fn deletion_in_progress(
    ctx: &SyncContext,
    job: &SyncJobRecord,
) -> Result<bool, DatabaseError> {
    if ctx.users.deletion_started_at(job.user_id).await?.is_some() {
        return Ok(true);
    }
    let Some(enrollment_id) = job.enrollment_id else {
        return Ok(false);
    };
    let Some(enrollment) = ctx.enrollments.find_by_id(enrollment_id).await? else {
        return Ok(false);
    };
    Ok(ctx
        .users
        .deletion_started_at(enrollment.user_id)
        .await?
        .is_some())
}

fn leave(error: DatabaseError) -> Step {
    tracing::error!(error = %error, "sync job lookup failed");
    Step::Leave
}

/// Waits that are not device faults. They stay retryable after the attempt cap.
fn keeps_waiting(code: &str) -> bool {
    matches!(
        code,
        SYNC_USER_NOT_PROVISIONED
            | DEVICE_INACTIVE
            | DEVICE_SECRET_UNAVAILABLE
            | DATABASE_UNAVAILABLE
            | CREDENTIAL_SECRET_UNAVAILABLE
    )
}

fn backoff_for(attempt: i32, config: SyncWorkerConfig) -> Duration {
    bounded_backoff(attempt, config.initial_backoff(), config.max_backoff())
}

fn bounded_backoff(attempt: i32, initial: Duration, cap: Duration) -> Duration {
    let exponent = u32::try_from(attempt.saturating_sub(1))
        .unwrap_or(16)
        .min(16);
    let multiplier = 1u32 << exponent;
    let base_ms = initial
        .as_millis()
        .saturating_mul(u128::from(multiplier))
        .min(cap.as_millis());
    let base = Duration::from_millis(u64::try_from(base_ms).unwrap_or(u64::MAX));
    let jitter_bound = (base.as_millis() / 4).max(1);
    let jitter =
        Duration::from_millis(rand::random::<u64>() % u64::try_from(jitter_bound).unwrap_or(1));
    base.saturating_add(jitter).min(cap)
}

fn chrono_delay(delay: Duration) -> chrono::Duration {
    chrono::Duration::from_std(delay).unwrap_or_else(|_| chrono::Duration::seconds(1))
}

fn shutdown_requested(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow()
}

async fn sleep_or_stop(shutdown: &mut watch::Receiver<bool>, pause: Duration) -> bool {
    if shutdown_requested(shutdown) {
        return false;
    }
    tokio::select! {
        changed = shutdown.changed() => changed.is_ok() && !shutdown_requested(shutdown),
        _ = tokio::time::sleep(pause) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{bounded_backoff, effect_of_matrix, keeps_waiting, SYNC_USER_NOT_PROVISIONED};
    use crate::domains::synchronization::SyncWorkerConfig;
    use crate::matrix::MatrixAdapterError;
    use std::time::Duration;

    #[test]
    fn timeout_retries_until_the_attempt_cap_and_auth_does_not() {
        let config = SyncWorkerConfig::try_new(Duration::from_secs(30))
            .expect("lease")
            .with_max_attempts(3);
        match effect_of_matrix(&MatrixAdapterError::Timeout, 1, config) {
            super::Effect::Retry("MATRIX_TIMEOUT") => {}
            other => panic!("expected retry, got {other:?}"),
        }
        match effect_of_matrix(&MatrixAdapterError::Timeout, 3, config) {
            super::Effect::Fail("MATRIX_TIMEOUT") => {}
            other => panic!("expected terminal timeout, got {other:?}"),
        }
        match effect_of_matrix(&MatrixAdapterError::AuthFailed, 1, config) {
            super::Effect::Fail("MATRIX_AUTH_FAILED") => {}
            other => panic!("expected permanent auth failure, got {other:?}"),
        }
        match effect_of_matrix(&MatrixAdapterError::ApiError { code: 7 }, 1, config) {
            super::Effect::Fail("MATRIX_API_ERROR") => {}
            other => panic!("expected permanent api error, got {other:?}"),
        }
        assert!(keeps_waiting(SYNC_USER_NOT_PROVISIONED));
    }

    #[test]
    fn backoff_stays_inside_the_cap_and_does_not_include_a_secret() {
        let initial = Duration::from_secs(15);
        let cap = Duration::from_secs(60);
        for attempt in 1..12 {
            let delay = bounded_backoff(attempt, initial, cap);
            assert!(delay <= cap);
            assert!(!delay.is_zero());
        }
        let shown = format!(
            "{:?}",
            effect_of_matrix(
                &MatrixAdapterError::InvalidArgument,
                1,
                SyncWorkerConfig::recommended(),
            )
        );
        assert!(!shown.contains("1234"));
        assert!(!shown.contains("user-pin"));
    }
}
