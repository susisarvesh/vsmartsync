use std::future::Future;

use chrono::{DateTime, Utc};
use thiserror::Error;
use uuid::Uuid;

use crate::database::models::UserRecord;
use crate::database::{DatabaseError, DbPool};

/// Why the local person cleanup did not commit.
#[derive(Debug)]
pub enum LocalRemovalError {
    /// The user row was already gone.
    NotFound,
    /// A pending, claimed, retry, or failed job matches this person.
    Blocked,
    /// This delete lease generation no longer owns the row.
    Stale,
    /// The transaction rolled back.
    Database(DatabaseError),
}

pub const USER_LIST_LIMIT: i64 = 200;

const USER_COLUMNS: &str = "
    id, username, status, matrix_user_id, short_name, full_name, reference_id,
    created_at, updated_at
";

#[derive(Clone)]
pub struct UserRepository {
    pool: DbPool,
}

impl UserRepository {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    pub async fn insert(&self, record: &UserRecord) -> Result<(), DatabaseError> {
        sqlx::query(
            r#"
            INSERT INTO users (
                id, username, status, matrix_user_id, short_name, full_name, reference_id,
                created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
            "#,
        )
        .bind(record.id)
        .bind(&record.username)
        .bind(&record.status)
        .bind(&record.matrix_user_id)
        .bind(&record.short_name)
        .bind(&record.full_name)
        .bind(record.reference_id)
        .bind(record.created_at)
        .bind(record.updated_at)
        .execute(&self.pool)
        .await
        .map_err(DatabaseError::Query)?;
        Ok(())
    }

    pub async fn find_by_id(&self, id: Uuid) -> Result<Option<UserRecord>, DatabaseError> {
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE id = $1");
        sqlx::query_as::<_, UserRecord>(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(DatabaseError::Query)
    }

    pub async fn find_by_ids(&self, ids: &[Uuid]) -> Result<Vec<UserRecord>, DatabaseError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE id = ANY($1)");
        sqlx::query_as::<_, UserRecord>(&sql)
            .bind(ids)
            .fetch_all(&self.pool)
            .await
            .map_err(DatabaseError::Query)
    }

    pub async fn list(&self) -> Result<Vec<UserRecord>, DatabaseError> {
        let sql = format!("SELECT {USER_COLUMNS} FROM users ORDER BY created_at DESC LIMIT $1");
        sqlx::query_as::<_, UserRecord>(&sql)
            .bind(USER_LIST_LIMIT)
            .fetch_all(&self.pool)
            .await
            .map_err(DatabaseError::Query)
    }

    pub async fn occupied_import_keys(
        &self,
        matrix_user_ids: &[String],
        reference_ids: &[i64],
    ) -> Result<Vec<(Option<String>, Option<i64>)>, DatabaseError> {
        sqlx::query_as(
            r#"
            SELECT matrix_user_id, reference_id
            FROM users
            WHERE matrix_user_id = ANY($1)
               OR reference_id = ANY($2)
            "#,
        )
        .bind(matrix_user_ids)
        .bind(reference_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(DatabaseError::Query)
    }

    pub async fn insert_all(&self, records: &[UserRecord]) -> Result<(), DatabaseError> {
        if records.is_empty() {
            return Ok(());
        }
        let ids: Vec<Uuid> = records.iter().map(|record| record.id).collect();
        let usernames: Vec<&str> = records
            .iter()
            .map(|record| record.username.as_str())
            .collect();
        let statuses: Vec<&str> = records
            .iter()
            .map(|record| record.status.as_str())
            .collect();
        let matrix_user_ids: Vec<Option<&str>> = records
            .iter()
            .map(|record| record.matrix_user_id.as_deref())
            .collect();
        let short_names: Vec<Option<&str>> = records
            .iter()
            .map(|record| record.short_name.as_deref())
            .collect();
        let full_names: Vec<Option<&str>> = records
            .iter()
            .map(|record| record.full_name.as_deref())
            .collect();
        let reference_ids: Vec<Option<i64>> =
            records.iter().map(|record| record.reference_id).collect();
        let created_at: Vec<_> = records.iter().map(|record| record.created_at).collect();
        let updated_at: Vec<_> = records.iter().map(|record| record.updated_at).collect();
        let mut tx = self.pool.begin().await.map_err(DatabaseError::Query)?;
        sqlx::query(
            r#"
            INSERT INTO users (
                id, username, status, matrix_user_id, short_name, full_name, reference_id,
                created_at, updated_at
            )
            SELECT * FROM UNNEST(
                $1::uuid[],
                $2::text[],
                $3::text[],
                $4::text[],
                $5::text[],
                $6::text[],
                $7::int8[],
                $8::timestamptz[],
                $9::timestamptz[]
            )
            "#,
        )
        .bind(&ids)
        .bind(&usernames)
        .bind(&statuses)
        .bind(&matrix_user_ids)
        .bind(&short_names)
        .bind(&full_names)
        .bind(&reference_ids)
        .bind(&created_at)
        .bind(&updated_at)
        .execute(&mut *tx)
        .await
        .map_err(DatabaseError::Query)?;
        tx.commit().await.map_err(DatabaseError::Query)?;
        Ok(())
    }

    pub async fn save(&self, record: &UserRecord) -> Result<Option<UserRecord>, DatabaseError> {
        let sql = format!(
            r#"
            UPDATE users
            SET username = $2,
                status = $3,
                matrix_user_id = $4,
                short_name = $5,
                full_name = $6,
                reference_id = $7,
                updated_at = $8
            WHERE id = $1
            RETURNING {USER_COLUMNS}
            "#
        );
        sqlx::query_as::<_, UserRecord>(&sql)
            .bind(record.id)
            .bind(&record.username)
            .bind(&record.status)
            .bind(&record.matrix_user_id)
            .bind(&record.short_name)
            .bind(&record.full_name)
            .bind(record.reference_id)
            .bind(record.updated_at)
            .fetch_optional(&self.pool)
            .await
            .map_err(DatabaseError::Query)
    }

    /// Store a display picture. List and detail queries do not select this column.
    pub async fn save_face_photo(&self, id: Uuid, image: &[u8]) -> Result<bool, DatabaseError> {
        let result =
            sqlx::query("UPDATE users SET face_photo = $2, updated_at = NOW() WHERE id = $1")
                .bind(id)
                .bind(image)
                .execute(&self.pool)
                .await
                .map_err(DatabaseError::Query)?;
        Ok(result.rows_affected() == 1)
    }

    /// Picture for one person. Absent when the person or the picture is missing.
    pub async fn face_photo(&self, id: Uuid) -> Result<Option<Vec<u8>>, DatabaseError> {
        let photo =
            sqlx::query_scalar::<_, Option<Vec<u8>>>("SELECT face_photo FROM users WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .map_err(DatabaseError::Query)?;
        Ok(photo.flatten())
    }

    pub async fn delete(&self, id: Uuid) -> Result<bool, DatabaseError> {
        let result = sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(DatabaseError::Query)?;
        Ok(result.rows_affected() > 0)
    }

    /// Whether device deletion has been started for this person.
    ///
    /// `None` means the row is absent or the marker is clear.
    pub async fn deletion_started_at(
        &self,
        user_id: Uuid,
    ) -> Result<Option<DateTime<Utc>>, DatabaseError> {
        let marker = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            "SELECT deletion_started_at FROM users WHERE id = $1",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(DatabaseError::Query)?;
        Ok(marker.flatten())
    }

    /// Lock the person and their enrollments, recheck blocking jobs, and set
    /// the deletion marker when it is empty. A marker that is already set is
    /// kept and this delete continues. The transaction commits before any
    /// device call.
    ///
    /// Enrollment rows are locked in `id` order after the user row. Jobs are
    /// locked after those enrollments. A job counts when its `user_id` is this
    /// person or its `enrollment_id` points at one of this person's enrollments.
    pub async fn begin_local_deletion(&self, user_id: Uuid) -> Result<(), LocalRemovalError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| LocalRemovalError::Database(DatabaseError::Query(error)))?;
        let result = begin_deletion_in_transaction(&mut tx, user_id).await;
        finish_removal(tx, result).await
    }

    /// Clear the marker after device deletion or local cleanup does not finish.
    /// The user row stays. A missing row is left unchanged.
    pub async fn clear_deletion_started(&self, user_id: Uuid) -> Result<(), DatabaseError> {
        let mut tx = self.pool.begin().await.map_err(DatabaseError::Query)?;
        let exists = sqlx::query_scalar::<_, Uuid>("SELECT id FROM users WHERE id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(DatabaseError::Query)?;
        if exists.is_some() {
            sqlx::query("UPDATE users SET deletion_started_at = NULL WHERE id = $1")
                .bind(user_id)
                .execute(&mut *tx)
                .await
                .map_err(DatabaseError::Query)?;
        }
        tx.commit().await.map_err(DatabaseError::Query)?;
        Ok(())
    }

    /// Clear the marker and the delete lease when this generation still owns both.
    /// A newer lease is left unchanged, including its marker.
    pub async fn abandon_matched_deletion(
        &self,
        user_id: Uuid,
        generation: i64,
    ) -> Result<(), MatrixOperationLeaseError> {
        let mut tx = self.pool.begin().await.map_err(lease_query)?;
        let result = abandon_deletion_in_transaction(&mut tx, user_id, generation).await;
        finish_lease(tx, result).await
    }

    /// Delete local rows only while this delete generation still owns the marker.
    ///
    /// The user row, enrollments in `id` order, and matching jobs are locked
    /// before the check. The transaction commits only when every delete runs.
    pub async fn commit_local_removal_for_delete_lease(
        &self,
        user_id: Uuid,
        generation: i64,
    ) -> Result<(), LocalRemovalError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| LocalRemovalError::Database(DatabaseError::Query(error)))?;
        let result = removal_for_delete_lease(&mut tx, user_id, generation).await;
        finish_removal(tx, result).await
    }

    /// Delete succeeded sync history and every local row for this person.
    ///
    /// The user row and matching `sync_jobs` rows are locked first. A pending,
    /// claimed, retry, or failed job aborts the transaction with nothing
    /// removed. Succeeded rows are removed before enrollments because both
    /// foreign keys restrict deletion. Enrollment sessions go before
    /// credentials for the same reason. One commit covers the whole cleanup.
    pub async fn commit_local_removal(&self, user_id: Uuid) -> Result<(), LocalRemovalError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| LocalRemovalError::Database(DatabaseError::Query(error)))?;
        let result = removal_in_transaction(&mut tx, user_id).await;
        finish_removal(tx, result).await
    }

    /// Read the lease columns. One row read does not take the operation lock.
    pub async fn matrix_operation_lease(
        &self,
        user_id: Uuid,
    ) -> Result<MatrixOperationLeaseView, MatrixOperationLeaseError> {
        let row = load_lease_row(&self.pool, user_id).await?;
        let Some(row) = row else {
            return Err(MatrixOperationLeaseError::NotFound);
        };
        Ok(classify_lease(&row))
    }

    /// Take the lease when it is idle or expired.
    ///
    /// The transaction commits before this method returns. It does not cover
    /// a later HTTP call, and an expired lease does not cancel a request the
    /// device has already accepted.
    ///
    /// `provision` is refused while `deletion_started_at` is set. `delete` is
    /// refused while a pending, claimed, retry, or failed sync job matches
    /// this person or one of their enrollments. A succeeded job does not.
    /// An operation without an expiry, or an expiry without an operation, is
    /// left unchanged.
    pub async fn acquire_matrix_operation(
        &self,
        user_id: Uuid,
        operation: MatrixOperation,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<MatrixOperationLease, MatrixOperationLeaseError> {
        self.acquire_matrix_operation_while(user_id, operation, now, until, std::future::ready(()))
            .await
    }

    /// Same acquire as [`Self::acquire_matrix_operation`]. `while_locked` runs
    /// after the user, enrollment, and job locks and before the commit.
    /// The future must not call Matrix and must not use this same connection.
    pub async fn acquire_matrix_operation_while<F>(
        &self,
        user_id: Uuid,
        operation: MatrixOperation,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
        while_locked: F,
    ) -> Result<MatrixOperationLease, MatrixOperationLeaseError>
    where
        F: Future<Output = ()> + Send,
    {
        if until <= now {
            return Err(MatrixOperationLeaseError::InvalidExpiry);
        }
        let mut tx = self.pool.begin().await.map_err(lease_query)?;
        let result =
            acquire_in_transaction(&mut tx, user_id, operation, now, until, while_locked).await;
        finish_lease(tx, result).await
    }

    /// Extend `until` for the lease that still has this operation and generation.
    /// The generation does not change. An expired lease is not extended.
    pub async fn renew_matrix_operation(
        &self,
        user_id: Uuid,
        operation: MatrixOperation,
        generation: i64,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<MatrixOperationLease, MatrixOperationLeaseError> {
        if until <= now {
            return Err(MatrixOperationLeaseError::InvalidExpiry);
        }
        let mut tx = self.pool.begin().await.map_err(lease_query)?;
        let result =
            renew_in_transaction(&mut tx, user_id, operation, generation, now, until).await;
        finish_lease(tx, result).await
    }

    /// Clear the lease when the operation and generation still match.
    /// The generation is left in place. A newer lease is not cleared.
    pub async fn release_matrix_operation(
        &self,
        user_id: Uuid,
        operation: MatrixOperation,
        generation: i64,
    ) -> Result<(), MatrixOperationLeaseError> {
        let mut tx = self.pool.begin().await.map_err(lease_query)?;
        let result = release_in_transaction(&mut tx, user_id, operation, generation).await;
        finish_lease(tx, result).await
    }
}

async fn finish_removal(
    tx: sqlx::Transaction<'_, sqlx::Postgres>,
    result: Result<(), LocalRemovalError>,
) -> Result<(), LocalRemovalError> {
    match result {
        Ok(()) => tx
            .commit()
            .await
            .map_err(|error| LocalRemovalError::Database(DatabaseError::Query(error))),
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

async fn begin_deletion_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
) -> Result<(), LocalRemovalError> {
    let marker = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
        "SELECT deletion_started_at FROM users WHERE id = $1 FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(query_error)?;
    let Some(marker) = marker else {
        return Err(LocalRemovalError::NotFound);
    };

    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM enrollments WHERE user_id = $1 ORDER BY id FOR UPDATE",
    )
    .bind(user_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(query_error)?;

    let statuses = sqlx::query_scalar::<_, String>(
        r#"
        SELECT status
        FROM sync_jobs
        WHERE user_id = $1
           OR enrollment_id IN (SELECT id FROM enrollments WHERE user_id = $1)
        FOR UPDATE
        "#,
    )
    .bind(user_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(query_error)?;
    if statuses
        .iter()
        .any(|status| matches!(status.as_str(), "pending" | "claimed" | "retry" | "failed"))
    {
        return Err(LocalRemovalError::Blocked);
    }

    if marker.is_none() {
        sqlx::query("UPDATE users SET deletion_started_at = NOW() WHERE id = $1")
            .bind(user_id)
            .execute(&mut **tx)
            .await
            .map_err(query_error)?;
    }
    Ok(())
}

async fn removal_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
) -> Result<(), LocalRemovalError> {
    let locked = sqlx::query_scalar::<_, Uuid>("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(user_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(query_error)?;
    if locked.is_none() {
        return Err(LocalRemovalError::NotFound);
    }

    let statuses = sqlx::query_scalar::<_, String>(
        r#"
        SELECT status
        FROM sync_jobs
        WHERE user_id = $1
           OR enrollment_id IN (SELECT id FROM enrollments WHERE user_id = $1)
        FOR UPDATE
        "#,
    )
    .bind(user_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(query_error)?;
    if statuses
        .iter()
        .any(|status| matches!(status.as_str(), "pending" | "claimed" | "retry" | "failed"))
    {
        return Err(LocalRemovalError::Blocked);
    }

    delete_local_rows(tx, user_id).await
}

async fn removal_for_delete_lease(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    generation: i64,
) -> Result<(), LocalRemovalError> {
    let locked = lock_lease(tx, user_id).await.map_err(lease_to_removal)?;
    if locked.blocking {
        return Err(LocalRemovalError::Blocked);
    }
    match classify_lease(&locked.row) {
        MatrixOperationLeaseView::Held(lease)
            if lease.operation == MatrixOperation::Delete
                && lease.generation == generation
                && locked.row.deletion_started_at.is_some() => {}
        _ => return Err(LocalRemovalError::Stale),
    }
    delete_local_rows(tx, user_id).await
}

async fn abandon_deletion_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    generation: i64,
) -> Result<(), MatrixOperationLeaseError> {
    let locked = lock_lease(tx, user_id).await?;
    match classify_lease(&locked.row) {
        MatrixOperationLeaseView::Held(lease)
            if lease.operation == MatrixOperation::Delete && lease.generation == generation => {}
        MatrixOperationLeaseView::Inconsistent { .. } => {
            return Err(MatrixOperationLeaseError::Inconsistent);
        }
        _ => return Err(MatrixOperationLeaseError::Stale),
    }
    sqlx::query(
        r#"
        UPDATE users
        SET deletion_started_at = NULL,
            matrix_operation = NULL,
            matrix_operation_until = NULL
        WHERE id = $1
          AND matrix_operation = 'delete'
          AND matrix_operation_generation = $2
        "#,
    )
    .bind(user_id)
    .bind(generation)
    .execute(&mut **tx)
    .await
    .map_err(lease_query)?;
    Ok(())
}

async fn delete_local_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
) -> Result<(), LocalRemovalError> {
    for statement in [
        r#"
        DELETE FROM sync_jobs
        WHERE status = 'succeeded'
          AND (
                user_id = $1
                OR enrollment_id IN (SELECT id FROM enrollments WHERE user_id = $1)
          )
        "#,
        "DELETE FROM enrollment_sessions WHERE user_id = $1",
        "DELETE FROM enrollments WHERE user_id = $1",
        "DELETE FROM credentials WHERE user_id = $1",
        "DELETE FROM device_users WHERE user_id = $1",
        "DELETE FROM user_devices WHERE user_id = $1",
        "DELETE FROM users WHERE id = $1",
    ] {
        sqlx::query(statement)
            .bind(user_id)
            .execute(&mut **tx)
            .await
            .map_err(query_error)?;
    }
    Ok(())
}

fn lease_to_removal(error: MatrixOperationLeaseError) -> LocalRemovalError {
    match error {
        MatrixOperationLeaseError::NotFound => LocalRemovalError::NotFound,
        MatrixOperationLeaseError::Database(error) => LocalRemovalError::Database(error),
        _ => LocalRemovalError::Stale,
    }
}

fn query_error(error: sqlx::Error) -> LocalRemovalError {
    LocalRemovalError::Database(DatabaseError::Query(error))
}

/// Which caller may start a Matrix operation for one person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatrixOperation {
    Provision,
    Delete,
}

impl MatrixOperation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Provision => "provision",
            Self::Delete => "delete",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "provision" => Some(Self::Provision),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }
}

/// A lease that was acquired or renewed. The generation identifies that acquire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixOperationLease {
    pub operation: MatrixOperation,
    pub generation: i64,
    pub until: DateTime<Utc>,
}

/// What the lease columns currently say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatrixOperationLeaseView {
    /// No operation and no expiry. `generation` is the last acquired value.
    Idle { generation: i64 },
    /// Both columns are set. `until` may already be in the past.
    Held(MatrixOperationLease),
    /// An operation without an expiry, an expiry without an operation, or an
    /// operation value this repository does not recognize.
    Inconsistent { generation: i64 },
}

/// Why a lease change did not commit.
#[derive(Debug, Error)]
pub enum MatrixOperationLeaseError {
    #[error("user was not found")]
    NotFound,
    /// An unexpired lease is already stored.
    #[error("matrix operation lease is held")]
    Busy,
    /// `provision` was asked for while `deletion_started_at` is set.
    #[error("user deletion has started")]
    DeletionStarted,
    /// `delete` was asked for while a pending, claimed, retry, or failed job matches.
    #[error("user has blocking sync jobs")]
    Blocked,
    /// The operation or generation is not the one stored.
    #[error("matrix operation lease generation does not match")]
    Stale,
    /// Renewal named the current generation after `until` had passed.
    #[error("matrix operation lease has expired")]
    Expired,
    /// The stored operation and expiry do not form a lease. The row was not changed.
    #[error("matrix operation lease is inconsistent")]
    Inconsistent,
    #[error("matrix operation was rejected")]
    InvalidOperation,
    /// `until` is not after `now`.
    #[error("matrix operation lease expiry is invalid")]
    InvalidExpiry,
    #[error("postgresql query failed")]
    Database(#[source] DatabaseError),
}

#[derive(Debug, sqlx::FromRow)]
struct LeaseColumns {
    deletion_started_at: Option<DateTime<Utc>>,
    matrix_operation: Option<String>,
    matrix_operation_generation: i64,
    matrix_operation_until: Option<DateTime<Utc>>,
}

fn lease_query(error: sqlx::Error) -> MatrixOperationLeaseError {
    let wrapped = DatabaseError::Query(error);
    if wrapped.is_check_violation() {
        return MatrixOperationLeaseError::InvalidOperation;
    }
    MatrixOperationLeaseError::Database(wrapped)
}

fn classify_lease(row: &LeaseColumns) -> MatrixOperationLeaseView {
    match (&row.matrix_operation, row.matrix_operation_until) {
        (None, None) => MatrixOperationLeaseView::Idle {
            generation: row.matrix_operation_generation,
        },
        (Some(operation), Some(until)) => match MatrixOperation::parse(operation) {
            Some(operation) => MatrixOperationLeaseView::Held(MatrixOperationLease {
                operation,
                generation: row.matrix_operation_generation,
                until,
            }),
            None => MatrixOperationLeaseView::Inconsistent {
                generation: row.matrix_operation_generation,
            },
        },
        _ => MatrixOperationLeaseView::Inconsistent {
            generation: row.matrix_operation_generation,
        },
    }
}

async fn finish_lease<T>(
    tx: sqlx::Transaction<'_, sqlx::Postgres>,
    result: Result<T, MatrixOperationLeaseError>,
) -> Result<T, MatrixOperationLeaseError> {
    match result {
        Ok(value) => tx.commit().await.map_err(lease_query).map(|()| value),
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

async fn load_lease_row(
    pool: &DbPool,
    user_id: Uuid,
) -> Result<Option<LeaseColumns>, MatrixOperationLeaseError> {
    sqlx::query_as::<_, LeaseColumns>(
        r#"
        SELECT deletion_started_at, matrix_operation, matrix_operation_generation,
               matrix_operation_until
        FROM users
        WHERE id = $1
        "#,
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(lease_query)
}

struct LockedLease {
    row: LeaseColumns,
    blocking: bool,
}

async fn lock_lease(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
) -> Result<LockedLease, MatrixOperationLeaseError> {
    let row = sqlx::query_as::<_, LeaseColumns>(
        r#"
        SELECT deletion_started_at, matrix_operation, matrix_operation_generation,
               matrix_operation_until
        FROM users
        WHERE id = $1
        FOR UPDATE
        "#,
    )
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(lease_query)?;
    let Some(row) = row else {
        return Err(MatrixOperationLeaseError::NotFound);
    };

    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM enrollments WHERE user_id = $1 ORDER BY id FOR UPDATE",
    )
    .bind(user_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(lease_query)?;

    let statuses = sqlx::query_scalar::<_, String>(
        r#"
        SELECT status
        FROM sync_jobs
        WHERE user_id = $1
           OR enrollment_id IN (SELECT id FROM enrollments WHERE user_id = $1)
        FOR UPDATE
        "#,
    )
    .bind(user_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(lease_query)?;
    let blocking = statuses
        .iter()
        .any(|status| matches!(status.as_str(), "pending" | "claimed" | "retry" | "failed"));
    Ok(LockedLease { row, blocking })
}

/// Lock this person, then accept the transaction only for this provision generation.
///
/// The caller writes in the same transaction. A mismatch rolls back with no write.
pub(crate) async fn require_provision_lease(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    generation: i64,
) -> Result<(), MatrixOperationLeaseError> {
    let locked = lock_lease(tx, user_id).await?;
    match classify_lease(&locked.row) {
        MatrixOperationLeaseView::Held(lease)
            if lease.operation == MatrixOperation::Provision && lease.generation == generation =>
        {
            Ok(())
        }
        MatrixOperationLeaseView::Inconsistent { .. } => {
            Err(MatrixOperationLeaseError::Inconsistent)
        }
        _ => Err(MatrixOperationLeaseError::Stale),
    }
}

async fn acquire_in_transaction<F>(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    operation: MatrixOperation,
    now: DateTime<Utc>,
    until: DateTime<Utc>,
    while_locked: F,
) -> Result<MatrixOperationLease, MatrixOperationLeaseError>
where
    F: Future<Output = ()> + Send,
{
    let locked = lock_lease(tx, user_id).await?;
    while_locked.await;
    let shape = classify_lease(&locked.row);
    if matches!(shape, MatrixOperationLeaseView::Inconsistent { .. }) {
        return Err(MatrixOperationLeaseError::Inconsistent);
    }
    if operation == MatrixOperation::Delete && locked.blocking {
        return Err(MatrixOperationLeaseError::Blocked);
    }
    if operation == MatrixOperation::Provision && locked.row.deletion_started_at.is_some() {
        return Err(MatrixOperationLeaseError::DeletionStarted);
    }
    if let MatrixOperationLeaseView::Held(held) = &shape {
        if held.until > now {
            return Err(MatrixOperationLeaseError::Busy);
        }
    }

    let generation = sqlx::query_scalar::<_, i64>(
        r#"
        UPDATE users
        SET matrix_operation = $2,
            matrix_operation_until = $3,
            matrix_operation_generation = matrix_operation_generation + 1
        WHERE id = $1
        RETURNING matrix_operation_generation
        "#,
    )
    .bind(user_id)
    .bind(operation.as_str())
    .bind(until)
    .fetch_one(&mut **tx)
    .await
    .map_err(lease_query)?;
    Ok(MatrixOperationLease {
        operation,
        generation,
        until,
    })
}

async fn renew_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    operation: MatrixOperation,
    generation: i64,
    now: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<MatrixOperationLease, MatrixOperationLeaseError> {
    let locked = lock_lease(tx, user_id).await?;
    let MatrixOperationLeaseView::Held(held) = classify_lease(&locked.row) else {
        return Err(match classify_lease(&locked.row) {
            MatrixOperationLeaseView::Inconsistent { .. } => {
                MatrixOperationLeaseError::Inconsistent
            }
            _ => MatrixOperationLeaseError::Stale,
        });
    };
    if held.operation != operation || held.generation != generation {
        return Err(MatrixOperationLeaseError::Stale);
    }
    if held.until <= now {
        return Err(MatrixOperationLeaseError::Expired);
    }
    sqlx::query(
        r#"
        UPDATE users
        SET matrix_operation_until = $2
        WHERE id = $1
          AND matrix_operation = $3
          AND matrix_operation_generation = $4
        "#,
    )
    .bind(user_id)
    .bind(until)
    .bind(operation.as_str())
    .bind(generation)
    .execute(&mut **tx)
    .await
    .map_err(lease_query)?;
    Ok(MatrixOperationLease {
        operation,
        generation,
        until,
    })
}

async fn release_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    operation: MatrixOperation,
    generation: i64,
) -> Result<(), MatrixOperationLeaseError> {
    let locked = lock_lease(tx, user_id).await?;
    let MatrixOperationLeaseView::Held(held) = classify_lease(&locked.row) else {
        return Err(match classify_lease(&locked.row) {
            MatrixOperationLeaseView::Inconsistent { .. } => {
                MatrixOperationLeaseError::Inconsistent
            }
            _ => MatrixOperationLeaseError::Stale,
        });
    };
    if held.operation != operation || held.generation != generation {
        return Err(MatrixOperationLeaseError::Stale);
    }
    sqlx::query(
        r#"
        UPDATE users
        SET matrix_operation = NULL,
            matrix_operation_until = NULL
        WHERE id = $1
          AND matrix_operation = $2
          AND matrix_operation_generation = $3
        "#,
    )
    .bind(user_id)
    .bind(operation.as_str())
    .bind(generation)
    .execute(&mut **tx)
    .await
    .map_err(lease_query)?;
    Ok(())
}
