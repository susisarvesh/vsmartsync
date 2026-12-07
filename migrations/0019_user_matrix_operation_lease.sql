-- Exclusive permission to start a Matrix call for one person.
-- The row is the lease. It is not held open as a database transaction during HTTP,
-- and an expiry does not cancel a request the device has already accepted.
--
-- matrix_operation and matrix_operation_until are both empty when nobody holds
-- the lease. A generation only increases when a new lease is acquired.
-- Renewal and release must name the generation that still owns the row.
-- A deletion marker and blocking sync jobs are enforced by the repository
-- when a lease is acquired. This migration does not change those rules.

ALTER TABLE users
    ADD COLUMN matrix_operation TEXT NULL,
    ADD COLUMN matrix_operation_until TIMESTAMPTZ NULL,
    ADD COLUMN matrix_operation_generation BIGINT NOT NULL DEFAULT 0;

ALTER TABLE users
    ADD CONSTRAINT users_matrix_operation_allowed
    CHECK (matrix_operation IS NULL OR matrix_operation IN ('provision', 'delete'));

ALTER TABLE users
    ADD CONSTRAINT users_matrix_operation_generation_nonnegative
    CHECK (matrix_operation_generation >= 0);
