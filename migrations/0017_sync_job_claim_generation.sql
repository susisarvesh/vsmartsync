-- Claim fencing. Completion must name the generation returned by the claim
-- that still owns the row. Recovery increments the generation, so an expired
-- worker cannot finish a job that a later worker has claimed.
--
-- set_user, set_pin, and delete_user are one device operation per person.
-- enrollment_id records which assignment asked for a PIN. It does not allow
-- a second active job for the same person and operation. Card and face
-- capture stay out of this table until a verified device operation exists.

ALTER TABLE sync_jobs
    ADD COLUMN claim_generation BIGINT NOT NULL DEFAULT 0;

ALTER TABLE sync_jobs
    ADD CONSTRAINT sync_jobs_claim_generation_nonnegative
    CHECK (claim_generation >= 0);

DROP INDEX sync_jobs_active_with_enrollment_unique;
DROP INDEX sync_jobs_active_without_enrollment_unique;

CREATE UNIQUE INDEX sync_jobs_active_user_operation_unique
    ON sync_jobs (device_id, user_id, operation)
    WHERE status IN ('pending', 'claimed', 'retry');
