//! Durable device operations.
//!
//! Each method commits before it returns. A caller must finish the database
//! call before it opens a Matrix HTTP request. This repository does not build
//! Matrix URLs and does not store passwords, authentication headers, or CGI
//! bodies. `last_error_code` accepts only a short stable code.

use chrono::{DateTime, Utc};
use thiserror::Error;
use uuid::Uuid;

use crate::database::models::SyncJobRecord;
use crate::database::repositories::users::{require_provision_lease, MatrixOperationLeaseError};
use crate::database::{DatabaseError, DbPool};

pub const SET_USER: &str = "set_user";
pub const SET_PIN: &str = "set_pin";
pub const DELETE_USER: &str = "delete_user";

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_CLAIMED: &str = "claimed";
pub const STATUS_SUCCEEDED: &str = "succeeded";
pub const STATUS_RETRY: &str = "retry";
pub const STATUS_FAILED: &str = "failed";

pub const SYNC_JOB_LIST_LIMIT: i64 = 200;
pub const SYNC_JOB_CLAIM_LIMIT: i64 = 32;
const SYNC_JOB_RECOVER_LIMIT: i64 = 200;

const JOB_COLUMNS: &str = "
    id, device_id, user_id, enrollment_id, operation, status,
    attempt_count, claim_generation, next_attempt_at, last_error_code,
    claimed_at, finished_at, created_at, updated_at
";

/// Insert payload. Status is always `pending`; the repository assigns it.
#[derive(Debug, Clone)]
pub struct NewSyncJob {
    pub id: Uuid,
    pub device_id: Uuid,
    pub user_id: Uuid,
    pub enrollment_id: Option<Uuid>,
    pub operation: String,
    pub next_attempt_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Error)]
pub enum SyncJobError {
    /// The operation, status, or error code was rejected. The message does
    /// not include the rejected value.
    #[error("sync job input was rejected")]
    Rejected,
    /// An active job already exists for this device, user, and operation.
    #[error("an active sync job already exists")]
    Conflict,
    /// The job's user, or the enrollment's user, has `deletion_started_at` set.
    #[error("sync job user is being deleted")]
    DeletionStarted,
    #[error("postgresql query failed")]
    Database(#[source] DatabaseError),
}

#[derive(Clone)]
pub struct SyncJobRepository {
    pool: DbPool,
}

impl SyncJobRepository {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    pub async fn insert(
        &self,
        job: &NewSyncJob,
        now: DateTime<Utc>,
    ) -> Result<SyncJobRecord, SyncJobError> {
        if !is_operation(&job.operation) {
            return Err(SyncJobError::Rejected);
        }
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let result = insert_in_transaction(&mut tx, job, now).await;
        match result {
            Ok(row) => {
                tx.commit().await.map_err(map_sqlx)?;
                Ok(row)
            }
            Err(error) => {
                let _ = tx.rollback().await;
                Err(error)
            }
        }
    }

    /// Status values for one device, user, and operation. Every status is
    /// included. There is no row limit: a finished `set_user` row stays in
    /// this table after `provisioned_at` is set.
    pub async fn statuses_for(
        &self,
        device_id: Uuid,
        user_id: Uuid,
        operation: &str,
    ) -> Result<Vec<String>, SyncJobError> {
        if !is_operation(operation) {
            return Err(SyncJobError::Rejected);
        }
        sqlx::query_scalar(
            r#"
            SELECT status
            FROM sync_jobs
            WHERE device_id = $1 AND user_id = $2 AND operation = $3
            ORDER BY created_at, id
            "#,
        )
        .bind(device_id)
        .bind(user_id)
        .bind(operation)
        .fetch_all(&self.pool)
        .await
        .map_err(map_sqlx)
    }

    /// A job that can still run, or a failed job that retry can run again.
    ///
    /// `pending`, `claimed`, `retry`, and `failed` match. `succeeded` does
    /// not: that row is history and the worker will not claim it. A row
    /// matches when `user_id` is this person, or when `enrollment_id` points
    /// at one of this person's enrollments.
    pub async fn has_blocking_for_user(&self, user_id: Uuid) -> Result<bool, SyncJobError> {
        sqlx::query_scalar(
            r#"
            SELECT EXISTS (
                SELECT 1
                FROM sync_jobs
                WHERE status IN ('pending', 'claimed', 'retry', 'failed')
                  AND (
                        user_id = $1
                        OR enrollment_id IN (
                            SELECT id FROM enrollments WHERE user_id = $1
                        )
                  )
            )
            "#,
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(map_sqlx)
    }

    /// Any job that would block deleting this person.
    ///
    /// Every status counts. A row matches when `user_id` is this person, or
    /// when `enrollment_id` points at one of this person's enrollments even
    /// if the job names another user. Deletion removes those enrollments, and
    /// the foreign key is `ON DELETE RESTRICT`.
    pub async fn exists_for_user(&self, user_id: Uuid) -> Result<bool, SyncJobError> {
        sqlx::query_scalar(
            r#"
            SELECT EXISTS (
                SELECT 1
                FROM sync_jobs
                WHERE user_id = $1
                   OR enrollment_id IN (
                        SELECT id FROM enrollments WHERE user_id = $1
                   )
            )
            "#,
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(map_sqlx)
    }

    pub async fn find_by_id(&self, id: Uuid) -> Result<Option<SyncJobRecord>, SyncJobError> {
        let sql = format!(
            r#"
            SELECT {JOB_COLUMNS}
            FROM sync_jobs
            WHERE id = $1
            "#
        );
        sqlx::query_as::<_, SyncJobRecord>(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_sqlx)
    }

    pub async fn find_by_device_and_status(
        &self,
        device_id: Uuid,
        status: &str,
        limit: i64,
    ) -> Result<Vec<SyncJobRecord>, SyncJobError> {
        if !is_status(status) {
            return Err(SyncJobError::Rejected);
        }
        let limit = clamp_batch(limit, SYNC_JOB_LIST_LIMIT);
        let sql = format!(
            r#"
            SELECT {JOB_COLUMNS}
            FROM sync_jobs
            WHERE device_id = $1 AND status = $2
            ORDER BY created_at, id
            LIMIT $3
            "#
        );
        sqlx::query_as::<_, SyncJobRecord>(&sql)
            .bind(device_id)
            .bind(status)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(map_sqlx)
    }

    /// Jobs already stored for these users on one device, including finished
    /// rows. The id list bounds the query.
    pub async fn find_for_device_users(
        &self,
        device_id: Uuid,
        user_ids: &[Uuid],
    ) -> Result<Vec<SyncJobRecord>, SyncJobError> {
        if user_ids.is_empty() {
            return Ok(Vec::new());
        }
        let limit = (user_ids.len() as i64).saturating_mul(20).clamp(1, 10_000);
        let sql = format!(
            r#"
            SELECT {JOB_COLUMNS}
            FROM sync_jobs
            WHERE device_id = $1 AND user_id = ANY($2)
            ORDER BY created_at, id
            LIMIT $3
            "#
        );
        sqlx::query_as::<_, SyncJobRecord>(&sql)
            .bind(device_id)
            .bind(user_ids)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(map_sqlx)
    }

    /// Claim due `pending` and `retry` rows. The transaction ends before this
    /// method returns. `attempt_count` increases by one for each claimed row.
    pub async fn claim_eligible(
        &self,
        device_id: Option<Uuid>,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<SyncJobRecord>, SyncJobError> {
        let limit = clamp_batch(limit, SYNC_JOB_CLAIM_LIMIT);
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let rows = sqlx::query_as::<_, SyncJobRecord>(
            r#"
            WITH picked AS (
                SELECT id
                FROM sync_jobs
                WHERE status IN ('pending', 'retry')
                  AND (next_attempt_at IS NULL OR next_attempt_at <= $1)
                  AND ($2::uuid IS NULL OR device_id = $2)
                ORDER BY next_attempt_at NULLS FIRST, created_at, id
                LIMIT $3
                FOR UPDATE SKIP LOCKED
            )
            UPDATE sync_jobs AS job
            SET status = 'claimed',
                claimed_at = $1,
                claim_generation = job.claim_generation + 1,
                attempt_count = job.attempt_count + 1,
                updated_at = $1
            FROM picked
            WHERE job.id = picked.id
              AND job.status IN ('pending', 'retry')
            RETURNING
                job.id, job.device_id, job.user_id, job.enrollment_id,
                job.operation, job.status, job.attempt_count, job.claim_generation,
                job.next_attempt_at, job.last_error_code, job.claimed_at,
                job.finished_at, job.created_at, job.updated_at
            "#,
        )
        .bind(now)
        .bind(device_id)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(rows)
    }

    /// Claim at most one due job per device.
    ///
    /// `device_ids` limits the claim. `None` considers every device. The
    /// transaction locks a window of due rows, keeps the oldest row for each
    /// device, and commits before it returns. Rows that were locked but not
    /// chosen stay `pending` or `retry` with the same attempt count.
    pub async fn claim_due_per_device(
        &self,
        now: DateTime<Utc>,
        limit: i64,
        device_ids: Option<&[Uuid]>,
    ) -> Result<Vec<SyncJobRecord>, SyncJobError> {
        let take = clamp_batch(limit, SYNC_JOB_CLAIM_LIMIT);
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let rows = sqlx::query_as::<_, SyncJobRecord>(
            r#"
            WITH locked AS (
                SELECT id, device_id, next_attempt_at, created_at
                FROM sync_jobs
                WHERE status IN ('pending', 'retry')
                  AND (next_attempt_at IS NULL OR next_attempt_at <= $1)
                  AND ($4::uuid[] IS NULL OR device_id = ANY($4))
                ORDER BY next_attempt_at NULLS FIRST, created_at, id
                LIMIT $2
                FOR UPDATE SKIP LOCKED
            ),
            picked AS (
                SELECT id
                FROM (
                    SELECT DISTINCT ON (device_id)
                        id, next_attempt_at, created_at
                    FROM locked
                    ORDER BY device_id, next_attempt_at NULLS FIRST, created_at, id
                ) AS one_device
                ORDER BY next_attempt_at NULLS FIRST, created_at, id
                LIMIT $3
            )
            UPDATE sync_jobs AS job
            SET status = 'claimed',
                claimed_at = $1,
                claim_generation = job.claim_generation + 1,
                attempt_count = job.attempt_count + 1,
                updated_at = $1
            FROM picked
            WHERE job.id = picked.id
              AND job.status IN ('pending', 'retry')
            RETURNING
                job.id, job.device_id, job.user_id, job.enrollment_id,
                job.operation, job.status, job.attempt_count, job.claim_generation,
                job.next_attempt_at, job.last_error_code, job.claimed_at,
                job.finished_at, job.created_at, job.updated_at
            "#,
        )
        .bind(now)
        .bind(SYNC_JOB_CLAIM_LIMIT)
        .bind(take)
        .bind(device_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(rows)
    }

    /// Put a claim back when this worker did not call the device.
    ///
    /// The generation still increases, so this worker can no longer complete
    /// the job. The attempt is given back because no device call was made.
    pub async fn return_unstarted_claim(
        &self,
        id: Uuid,
        claim_generation: i64,
        now: DateTime<Utc>,
        next_attempt_at: DateTime<Utc>,
    ) -> Result<Option<SyncJobRecord>, SyncJobError> {
        sqlx::query_as::<_, SyncJobRecord>(&return_unstarted_statement())
            .bind(id)
            .bind(claim_generation)
            .bind(next_attempt_at)
            .bind(now)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_sqlx)
    }

    /// Last database step before `set_user` or `set_pin` HTTP.
    ///
    /// Locks the user, that person's enrollments, and the matching sync jobs
    /// in the same order as deletion. The claim is returned in this
    /// transaction when `deletion_started_at` is set. The transaction commits
    /// before the caller opens HTTP, so a later delete can still set the
    /// marker before the request reaches the device.
    ///
    /// `while_locked` runs after those locks and before the commit. Production
    /// passes a ready future. Tests use it to observe the lock.
    pub async fn authorize_claimed_call<F>(
        &self,
        user_id: Uuid,
        job_id: Uuid,
        claim_generation: i64,
        now: DateTime<Utc>,
        next_attempt_at: DateTime<Utc>,
        while_locked: F,
    ) -> Result<DeviceCallPermit, SyncJobError>
    where
        F: std::future::Future<Output = ()> + Send,
    {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let result = authorize_in_transaction(
            &mut tx,
            user_id,
            job_id,
            claim_generation,
            now,
            next_attempt_at,
            while_locked,
        )
        .await;
        match result {
            Ok(permit) => {
                tx.commit().await.map_err(map_sqlx)?;
                Ok(permit)
            }
            Err(error) => {
                let _ = tx.rollback().await;
                Err(error)
            }
        }
    }

    /// Return claimed rows whose claim is at or before `claimed_before` to
    /// `pending`. `device_ids` limits recovery. `None` considers every device.
    /// The caller chooses the lease cutoff. The claim generation increases,
    /// so the expired claim can no longer complete the job.
    pub async fn recover_expired_claims(
        &self,
        claimed_before: DateTime<Utc>,
        now: DateTime<Utc>,
        device_ids: Option<&[Uuid]>,
    ) -> Result<i64, SyncJobError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let recovered = sqlx::query_scalar::<_, Uuid>(
            r#"
            WITH expired AS (
                SELECT id
                FROM sync_jobs
                WHERE status = 'claimed'
                  AND claimed_at IS NOT NULL
                  AND claimed_at <= $1
                  AND ($4::uuid[] IS NULL OR device_id = ANY($4))
                ORDER BY claimed_at, id
                LIMIT $2
                FOR UPDATE SKIP LOCKED
            )
            UPDATE sync_jobs AS job
            SET status = 'pending',
                claimed_at = NULL,
                claim_generation = job.claim_generation + 1,
                updated_at = $3
            FROM expired
            WHERE job.id = expired.id
              AND job.status = 'claimed'
            RETURNING job.id
            "#,
        )
        .bind(claimed_before)
        .bind(SYNC_JOB_RECOVER_LIMIT)
        .bind(now)
        .bind(device_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_sqlx)?;
        tx.commit().await.map_err(map_sqlx)?;
        Ok(i64::try_from(recovered.len()).unwrap_or(SYNC_JOB_RECOVER_LIMIT))
    }

    /// Mark a claimed job succeeded only while this provision generation owns the user.
    ///
    /// The user lock and the job update commit together. `Ok(None)` means the
    /// lease matched and the claim did not. A stale lease writes nothing.
    pub async fn record_success_for_provision_lease(
        &self,
        user_id: Uuid,
        job_id: Uuid,
        claim_generation: i64,
        lease_generation: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<SyncJobRecord>, MatrixOperationLeaseError> {
        let mut tx = self.pool.begin().await.map_err(lease_job_error)?;
        if let Err(error) = require_provision_lease(&mut tx, user_id, lease_generation).await {
            let _ = tx.rollback().await;
            return Err(error);
        }
        let sql = format!(
            r#"
            UPDATE sync_jobs
            SET status = 'succeeded',
                finished_at = $3,
                claimed_at = NULL,
                last_error_code = NULL,
                next_attempt_at = NULL,
                updated_at = $3
            WHERE id = $1 AND status = 'claimed' AND claim_generation = $2
            RETURNING {JOB_COLUMNS}
            "#
        );
        let row = sqlx::query_as::<_, SyncJobRecord>(&sql)
            .bind(job_id)
            .bind(claim_generation)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await
            .map_err(lease_job_error)?;
        tx.commit().await.map_err(lease_job_error)?;
        Ok(row)
    }

    /// Mark a claimed job succeeded. Returns `None` when this generation does
    /// not own the claim.
    pub async fn record_success(
        &self,
        id: Uuid,
        claim_generation: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<SyncJobRecord>, SyncJobError> {
        self.finish_claimed(
            r#"
            UPDATE sync_jobs
            SET status = 'succeeded',
                finished_at = $3,
                claimed_at = NULL,
                last_error_code = NULL,
                next_attempt_at = NULL,
                updated_at = $3
            WHERE id = $1 AND status = 'claimed' AND claim_generation = $2
            "#,
            id,
            claim_generation,
            now,
        )
        .await
    }

    /// Schedule another attempt. `error_code` must be a stable code.
    /// Returns `None` when this generation does not own the claim.
    pub async fn record_retry(
        &self,
        id: Uuid,
        claim_generation: i64,
        now: DateTime<Utc>,
        next_attempt_at: DateTime<Utc>,
        error_code: &str,
    ) -> Result<Option<SyncJobRecord>, SyncJobError> {
        if !is_stable_error_code(error_code) {
            return Err(SyncJobError::Rejected);
        }
        let sql = format!(
            r#"
            UPDATE sync_jobs
            SET status = 'retry',
                next_attempt_at = $3,
                last_error_code = $4,
                claimed_at = NULL,
                finished_at = NULL,
                updated_at = $5
            WHERE id = $1 AND status = 'claimed' AND claim_generation = $2
            RETURNING {JOB_COLUMNS}
            "#
        );
        sqlx::query_as::<_, SyncJobRecord>(&sql)
            .bind(id)
            .bind(claim_generation)
            .bind(next_attempt_at)
            .bind(error_code)
            .bind(now)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_sqlx)
    }

    /// Put one failed job back to `pending` on the same row.
    ///
    /// The claim generation increases, so the worker that recorded the failure
    /// can no longer finish this job. `attempt_count` returns to zero so the
    /// worker's automatic attempt budget starts again. Returns `None` when
    /// the row is no longer the failed generation that was checked.
    pub async fn requeue_failed(
        &self,
        id: Uuid,
        claim_generation: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<SyncJobRecord>, SyncJobError> {
        let mut tx = self.pool.begin().await.map_err(map_sqlx)?;
        let result = requeue_in_transaction(&mut tx, id, claim_generation, now).await;
        match result {
            Ok(row) => {
                tx.commit().await.map_err(map_sqlx)?;
                Ok(row)
            }
            Err(error) => {
                let _ = tx.rollback().await;
                Err(error)
            }
        }
    }

    /// Mark a claimed job permanently failed. `error_code` must be a stable
    /// code. Returns `None` when this generation does not own the claim.
    pub async fn record_failure(
        &self,
        id: Uuid,
        claim_generation: i64,
        now: DateTime<Utc>,
        error_code: &str,
    ) -> Result<Option<SyncJobRecord>, SyncJobError> {
        if !is_stable_error_code(error_code) {
            return Err(SyncJobError::Rejected);
        }
        let sql = format!(
            r#"
            UPDATE sync_jobs
            SET status = 'failed',
                last_error_code = $3,
                finished_at = $4,
                claimed_at = NULL,
                next_attempt_at = NULL,
                updated_at = $4
            WHERE id = $1 AND status = 'claimed' AND claim_generation = $2
            RETURNING {JOB_COLUMNS}
            "#
        );
        sqlx::query_as::<_, SyncJobRecord>(&sql)
            .bind(id)
            .bind(claim_generation)
            .bind(error_code)
            .bind(now)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_sqlx)
    }

    async fn finish_claimed(
        &self,
        statement: &str,
        id: Uuid,
        claim_generation: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<SyncJobRecord>, SyncJobError> {
        let sql = format!("{statement} RETURNING {JOB_COLUMNS}");
        sqlx::query_as::<_, SyncJobRecord>(&sql)
            .bind(id)
            .bind(claim_generation)
            .bind(now)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_sqlx)
    }
}

fn clamp_batch(requested: i64, max: i64) -> i64 {
    requested.clamp(1, max)
}

/// Whether the worker may call Matrix for this claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceCallPermit {
    /// The marker is clear and this generation still owns the claim.
    Allowed,
    /// The marker was set. The claim is pending again.
    Returned,
    /// The user row is gone and this generation still owns the claim.
    UserMissing,
    /// The job is gone, or this generation no longer owns it.
    Superseded,
}

fn return_unstarted_statement() -> String {
    format!(
        r#"
        UPDATE sync_jobs
        SET status = 'pending',
            claimed_at = NULL,
            attempt_count = GREATEST(attempt_count - 1, 0),
            claim_generation = claim_generation + 1,
            next_attempt_at = $3,
            updated_at = $4
        WHERE id = $1 AND status = 'claimed' AND claim_generation = $2
        RETURNING {JOB_COLUMNS}
        "#
    )
}

async fn authorize_in_transaction<F>(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    job_id: Uuid,
    claim_generation: i64,
    now: DateTime<Utc>,
    next_attempt_at: DateTime<Utc>,
    while_locked: F,
) -> Result<DeviceCallPermit, SyncJobError>
where
    F: std::future::Future<Output = ()> + Send,
{
    let marker = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
        "SELECT deletion_started_at FROM users WHERE id = $1 FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx)?;

    if marker.is_some() {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM enrollments WHERE user_id = $1 ORDER BY id FOR UPDATE",
        )
        .bind(user_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(map_sqlx)?;
    }

    let jobs = sqlx::query_as::<_, LockedJob>(
        r#"
        SELECT id, status, claim_generation
        FROM sync_jobs
        WHERE user_id = $1
           OR enrollment_id IN (SELECT id FROM enrollments WHERE user_id = $1)
        FOR UPDATE
        "#,
    )
    .bind(user_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_sqlx)?;

    while_locked.await;

    let Some(marker) = marker else {
        let owned = jobs.iter().any(|job| {
            job.id == job_id
                && job.status == STATUS_CLAIMED
                && job.claim_generation == claim_generation
        });
        return Ok(if owned {
            DeviceCallPermit::UserMissing
        } else {
            DeviceCallPermit::Superseded
        });
    };

    let owned = jobs.into_iter().find(|job| job.id == job_id);
    let Some(owned) = owned else {
        return Ok(DeviceCallPermit::Superseded);
    };
    if owned.status != STATUS_CLAIMED || owned.claim_generation != claim_generation {
        return Ok(DeviceCallPermit::Superseded);
    }
    if marker.is_some() {
        let returned = sqlx::query_as::<_, SyncJobRecord>(&return_unstarted_statement())
            .bind(job_id)
            .bind(claim_generation)
            .bind(next_attempt_at)
            .bind(now)
            .fetch_optional(&mut **tx)
            .await
            .map_err(map_sqlx)?;
        return Ok(if returned.is_some() {
            DeviceCallPermit::Returned
        } else {
            DeviceCallPermit::Superseded
        });
    }
    Ok(DeviceCallPermit::Allowed)
}

#[derive(Debug, sqlx::FromRow)]
struct LockedJob {
    id: Uuid,
    status: String,
    claim_generation: i64,
}

async fn insert_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &NewSyncJob,
    now: DateTime<Utc>,
) -> Result<SyncJobRecord, SyncJobError> {
    reject_deleting_owner(&mut *tx, job.user_id, job.enrollment_id).await?;
    let sql = format!(
        r#"
        INSERT INTO sync_jobs (
            id, device_id, user_id, enrollment_id, operation, status,
            attempt_count, claim_generation, next_attempt_at, last_error_code,
            claimed_at, finished_at, created_at, updated_at
        )
        VALUES ($1, $2, $3, $4, $5, 'pending', 0, 0, $6, NULL, NULL, NULL, $7, $7)
        RETURNING {JOB_COLUMNS}
        "#
    );
    sqlx::query_as::<_, SyncJobRecord>(&sql)
        .bind(job.id)
        .bind(job.device_id)
        .bind(job.user_id)
        .bind(job.enrollment_id)
        .bind(&job.operation)
        .bind(job.next_attempt_at)
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(map_sqlx)
}

async fn requeue_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    claim_generation: i64,
    now: DateTime<Utc>,
) -> Result<Option<SyncJobRecord>, SyncJobError> {
    let existing = sqlx::query_as::<_, (Uuid, Option<Uuid>)>(
        "SELECT user_id, enrollment_id FROM sync_jobs WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_sqlx)?;
    let Some((user_id, enrollment_id)) = existing else {
        return Ok(None);
    };
    reject_deleting_owner(&mut *tx, user_id, enrollment_id).await?;
    let sql = format!(
        r#"
        UPDATE sync_jobs
        SET status = 'pending',
            attempt_count = 0,
            claim_generation = claim_generation + 1,
            next_attempt_at = NULL,
            last_error_code = NULL,
            claimed_at = NULL,
            finished_at = NULL,
            updated_at = $3
        WHERE id = $1 AND status = 'failed' AND claim_generation = $2
        RETURNING {JOB_COLUMNS}
        "#
    );
    sqlx::query_as::<_, SyncJobRecord>(&sql)
        .bind(id)
        .bind(claim_generation)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)
}

/// Lock the job user, and the enrollment owner when that row exists, in
/// ascending id order. Then lock the enrollment. Insertion and retry both use
/// this order, which matches person deletion (user, then enrollments).
///
/// An enrollment must belong to the job's user. A deletion marker on either
/// locked user rejects the write. The caller commits or rolls back.
async fn reject_deleting_owner(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    enrollment_id: Option<Uuid>,
) -> Result<(), SyncJobError> {
    let peeked_owner = match enrollment_id {
        Some(enrollment_id) => {
            sqlx::query_scalar::<_, Uuid>("SELECT user_id FROM enrollments WHERE id = $1")
                .bind(enrollment_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(map_sqlx)?
        }
        None => None,
    };
    let mut owner_ids = vec![user_id];
    if let Some(owner) = peeked_owner {
        owner_ids.push(owner);
    }
    owner_ids.sort();
    owner_ids.dedup();

    let mut deleting = false;
    let mut job_user_locked = false;
    for owner_id in &owner_ids {
        let marker = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            "SELECT deletion_started_at FROM users WHERE id = $1 FOR UPDATE",
        )
        .bind(owner_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        let Some(marker) = marker else {
            if *owner_id == user_id {
                return Err(SyncJobError::Rejected);
            }
            continue;
        };
        if *owner_id == user_id {
            job_user_locked = true;
        }
        if marker.is_some() {
            deleting = true;
        }
    }
    if !job_user_locked {
        return Err(SyncJobError::Rejected);
    }

    if let Some(enrollment_id) = enrollment_id {
        let owner = sqlx::query_scalar::<_, Uuid>(
            "SELECT user_id FROM enrollments WHERE id = $1 FOR UPDATE",
        )
        .bind(enrollment_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx)?;
        let Some(owner) = owner else {
            return Err(SyncJobError::Rejected);
        };
        if !owner_ids.contains(&owner) {
            return Err(SyncJobError::Rejected);
        }
        if deleting {
            return Err(SyncJobError::DeletionStarted);
        }
        if owner != user_id {
            return Err(SyncJobError::Rejected);
        }
    } else if deleting {
        return Err(SyncJobError::DeletionStarted);
    }
    Ok(())
}

fn is_operation(operation: &str) -> bool {
    matches!(operation, SET_USER | SET_PIN | DELETE_USER)
}

fn is_status(status: &str) -> bool {
    matches!(
        status,
        STATUS_PENDING | STATUS_CLAIMED | STATUS_SUCCEEDED | STATUS_RETRY | STATUS_FAILED
    )
}

/// Stable codes such as `MATRIX_TIMEOUT`. Rejects bodies, headers, and secrets.
pub(crate) fn is_stable_error_code(code: &str) -> bool {
    let mut chars = code.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_uppercase() || code.len() > 64 {
        return false;
    }
    chars.all(|character| {
        character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_'
    })
}

fn lease_job_error(error: sqlx::Error) -> MatrixOperationLeaseError {
    MatrixOperationLeaseError::Database(DatabaseError::Query(error))
}

fn map_sqlx(error: sqlx::Error) -> SyncJobError {
    let wrapped = DatabaseError::Query(error);
    if wrapped.is_unique_violation() {
        return SyncJobError::Conflict;
    }
    if wrapped.is_check_violation() || wrapped.is_foreign_key_violation() {
        return SyncJobError::Rejected;
    }
    SyncJobError::Database(wrapped)
}

#[cfg(test)]
mod tests {
    use super::is_stable_error_code;

    #[test]
    fn stable_error_codes_reject_bodies_and_secrets() {
        assert!(is_stable_error_code("MATRIX_TIMEOUT"));
        assert!(is_stable_error_code("MATRIX_UNREACHABLE"));
        assert!(is_stable_error_code("MATRIX_AUTH_FAILED"));
        assert!(!is_stable_error_code(""));
        assert!(!is_stable_error_code("password=secret"));
        assert!(!is_stable_error_code("Authorization: Basic abc"));
        assert!(!is_stable_error_code("Response-Code=0"));
        assert!(!is_stable_error_code("matrix_timeout"));
        assert!(!is_stable_error_code(&"A".repeat(65)));
    }
}
