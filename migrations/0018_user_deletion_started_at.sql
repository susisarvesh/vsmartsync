-- Marks a person while direct device deletion is in progress.
-- Sync-job inserts and retries lock this row and stop when the timestamp is set.
-- The column is cleared if device deletion fails, and it disappears with the user row
-- when local cleanup commits. It is not a worker lease and does not stop an HTTP
-- request that already left this database.

ALTER TABLE users
    ADD COLUMN deletion_started_at TIMESTAMPTZ NULL;
