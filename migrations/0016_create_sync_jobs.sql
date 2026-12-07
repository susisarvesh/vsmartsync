-- Durable device operations. One row is one attempt to push or remove a
-- person on one door. This table does not call Matrix and does not store
-- passwords, authentication headers, or CGI bodies.
--
-- PostgreSQL unique indexes treat NULL as distinct. Two partial indexes
-- enforce one active job when enrollment_id is set and one active job when
-- it is not. Succeeded and failed rows remain as history.

CREATE TABLE sync_jobs (
    id UUID PRIMARY KEY,
    device_id UUID NOT NULL REFERENCES devices (id) ON DELETE RESTRICT,
    user_id UUID NOT NULL REFERENCES users (id) ON DELETE RESTRICT,
    enrollment_id UUID NULL REFERENCES enrollments (id) ON DELETE RESTRICT,
    operation TEXT NOT NULL,
    status TEXT NOT NULL,
    attempt_count INTEGER NOT NULL,
    next_attempt_at TIMESTAMPTZ NULL,
    last_error_code TEXT NULL,
    claimed_at TIMESTAMPTZ NULL,
    finished_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    CONSTRAINT sync_jobs_operation_allowed CHECK (
        operation IN ('set_user', 'set_pin', 'delete_user')
    ),
    CONSTRAINT sync_jobs_status_allowed CHECK (
        status IN ('pending', 'claimed', 'succeeded', 'retry', 'failed')
    ),
    CONSTRAINT sync_jobs_attempt_count_nonnegative CHECK (attempt_count >= 0),
    CONSTRAINT sync_jobs_error_code_shape CHECK (
        last_error_code IS NULL
        OR last_error_code ~ '^[A-Z][A-Z0-9_]{0,63}$'
    ),
    CONSTRAINT sync_jobs_claim_timestamp CHECK (
        (status = 'claimed' AND claimed_at IS NOT NULL)
        OR (status <> 'claimed' AND claimed_at IS NULL)
    ),
    CONSTRAINT sync_jobs_finish_timestamp CHECK (
        (status IN ('succeeded', 'failed') AND finished_at IS NOT NULL)
        OR (status IN ('pending', 'claimed', 'retry') AND finished_at IS NULL)
    ),
    CONSTRAINT sync_jobs_retry_schedule CHECK (
        status <> 'retry' OR next_attempt_at IS NOT NULL
    ),
    CONSTRAINT sync_jobs_failure_has_code CHECK (
        status NOT IN ('retry', 'failed') OR last_error_code IS NOT NULL
    ),
    CONSTRAINT sync_jobs_success_clears_code CHECK (
        status <> 'succeeded' OR last_error_code IS NULL
    )
);

CREATE UNIQUE INDEX sync_jobs_active_with_enrollment_unique
    ON sync_jobs (device_id, user_id, operation, enrollment_id)
    WHERE status IN ('pending', 'claimed', 'retry')
      AND enrollment_id IS NOT NULL;

CREATE UNIQUE INDEX sync_jobs_active_without_enrollment_unique
    ON sync_jobs (device_id, user_id, operation)
    WHERE status IN ('pending', 'claimed', 'retry')
      AND enrollment_id IS NULL;

CREATE INDEX sync_jobs_device_status_created_idx
    ON sync_jobs (device_id, status, created_at, id);

CREATE INDEX sync_jobs_claimable_idx
    ON sync_jobs (next_attempt_at, created_at, id)
    WHERE status IN ('pending', 'retry');

CREATE INDEX sync_jobs_claimed_at_idx
    ON sync_jobs (claimed_at, id)
    WHERE status = 'claimed';
