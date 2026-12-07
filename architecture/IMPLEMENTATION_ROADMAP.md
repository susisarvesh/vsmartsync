# Implementation roadmap

**Status:** Proposed. Do not start implementation until this roadmap is approved.
**Depends on:** `architecture/IMPLEMENTATION_GAP_ANALYSIS.md`
**Date:** 2026-12-06

Completed work is listed so it is not rebuilt. New work is only the gap.

## Already complete (do not rebuild)

| Area | Evidence |
| --- | --- |
| Tauri command boundary | `src/services/*`, `src-tauri/src/lib.rs` |
| User CRUD, import, activate, deactivate, delete-on-devices | `domains/users`, `tests/users_postgres.rs` |
| Device CRUD, encrypted password, subnet scan, basic-config probe | `domains/devices`, `tests/devices_postgres.rs` |
| Local card and PIN credentials | `domains/credentials`, `tests/credentials_postgres.rs` |
| Local enrollment assignment and status transitions | `domains/enrollments/service.rs`, `tests/enrollments_postgres.rs` |
| Physical enroll session, `set_user`, `enrolluser`, no template storage | `domains/enrollments/hardware.rs` |
| `device_users` allocation and `provisioned_at` | `tests/device_users_postgres.rs` |
| CGI client and adapter for the methods listed in the gap analysis | `matrix/client/mod.rs`, `matrix/adapter/mod.rs` |
| HTTP event poll, cursor, bounded concurrency | `domains/events`, `common/workload.rs` |
| AES-256-GCM vault | `common/device_secrets.rs`, ADR-009 |

## Order

Phase 0 blocks card download and the exact read-back query. It does not block a job engine that uses `set_user` and `set_pin`, which are already tested against wiremock. Phase 4 is the first working release of the thirteen-step flow for user provisioning and for PIN. Card download waits on Phase 0. USB licensing stays after sync works.

## Phase 0 — Resolve unknowns

### 0.1 Record a lab transcript for user read-back

- **Do:** On one authorized door, `users?action=set` then `users?action=get` for the same `user-id`. Save the response body with secrets redacted.
- **Modify:** Notes only, unless the body contradicts `evaluate_matrix_response`.
- **New files:** A redacted note under `architecture/`. Do not commit passwords.
- **Depends on:** A door and the existing client.
- **Tests:** None in CI. The note must quote `Response-Code` and the user fields that came back.
- **Acceptance:** Either get-after-set is safe to call from the worker, or the note says which field must not be trusted.
- **Priority:** P0

### 0.2 Decide the card path without inventing a query

- **Do:** Compare a `credential?action=get&type=2` body after a successful `enrolluser` card capture with ADR-012. If neither the guide example nor this body shows `action=set` parameters, the supported card operation remains `enrolluser` only.
- **Modify:** None until the decision is written.
- **New files:** Decision note next to this roadmap.
- **Depends on:** The same door. Independent of 0.1.
- **Tests:** Existing `credential_get_sends_user_id_and_parses_success` still passes. No new set request.
- **Acceptance:** A written choice: “card sync is enroll-at-the-door only” or “set uses these exact parameters,” each parameter copied from the guide or the transcript.
- **Priority:** P0

### 0.3 Confirm PIN does not need `credential?action=set`

- **Do:** On the door, after `set_user`, call the existing `set_pin` shape (`user-id`, `user-pin`, no `ref-user-id`). Confirm entry or a credential get. Do not add a second CGI form if this works.
- **Modify:** None in this phase.
- **Depends on:** Adapter `set_pin` (`set_pin_sends_user_pin_without_ref_user_id`).
- **Acceptance:** PIN either is the device operation for job type `set_pin`, or the note explains the failure code.
- **Priority:** P0

### 0.4 Event sequence across a reboot

- **Do:** Note rollover and sequence before and after a door reboot. Compare with `device_event_cursors` rules in `domains/events`.
- **Modify:** Cursor code only if the transcript shows a skip or a duplicate that the unit tests do not already define.
- **Acceptance:** The note says HTTP catch-up matched, or it did not, with the two sequence pairs.
- **Priority:** P1

## Phase 1 — User and device gaps that are real

Do not rebuild create, update, or password storage.

### 1.1 Keyset pagination for users

- **Do:** `UserRepository::list` takes a cursor `(created_at, id)` and a page size. `USER_LIST_LIMIT` (200) may remain the page size. It must not be the whole population.
- **Modify:** `src-tauri/src/database/repositories/users.rs`, `domains/users/service.rs`, `commands.rs` `list_users`, `src/services/users.ts`, `src/pages/UsersPage.tsx`.
- **New files:** None. Add an index only if `EXPLAIN` on a large copy shows a sort.
- **Depends on:** Nothing in Phase 0.
- **Tests:** Extend `users_postgres.rs` with more than 200 rows and two pages. The WebView must not receive the full set in one invoke.
- **Acceptance:** Page 2 returns different ids. A bad cursor returns an empty page, not a SQL error string.
- **Priority:** P1

### 1.2 The same page contract for devices and events

- **Do:** `DEVICE_LIST_LIMIT` and `ACCESS_EVENT_LIST_LIMIT` become page size, with a cursor.
- **Modify:** `database/repositories/devices.rs`, `access_events.rs`, the device and access-log commands, `DevicesPage.tsx`, `AccessLogsPage.tsx`.
- **Tests:** A Postgres test with more than 200 devices or events.
- **Acceptance:** Same as 1.1.
- **Priority:** P1

### 1.3 Leave device model empty until reader-config is shown

- **Do:** No new discovery call. The device form already allows an empty model.
- **Acceptance:** Create device still does not require `reader-config`.
- **Priority:** P3 (explicitly no work)

## Phase 2 — Credentials and enrollment assignments

Local behavior is done. This phase only connects it to jobs. Land 2.1 in the same change as the job insert so there is no unused queue.

### 2.1 Enrollment insert is the desired-state signal

- **Do:** `create_enrollment` remains the local write. After commit, one job is created for that enrollment when the credential type is `pin` and Phase 0.3 succeeded. Card and face enrollments do not get an automatic `enrolluser` job.
- **Modify:** `domains/enrollments/service.rs`. Call `domains/synchronization`, not CGI.
- **New files:** The insert function is Phase 4’s. This task is the call site.
- **Depends on:** Phase 4 table. Phase 0.3 for PIN.
- **Tests:** `enrollments_create_list_cancel_retry_revoke` still passes. A new test: a PIN enrollment inserts one pending job and does not open a socket.
- **Acceptance:** Cancelling a pending enrollment cancels a job that has not started. An in-flight job is not deleted under the worker.
- **Priority:** P0

### 2.2 Do not auto-retry physical capture

- **Do:** `retry_enrollment` stays a local status change for rows that never called `enrolluser`. A failed capture session is retried only when the operator starts a new session.
- **Modify:** `domains/enrollments/service.rs`. If a job type for capture is ever added, exclude it from automatic retry.
- **Tests:** Existing revoke/retry test. A unit test that a failed session is not a sync job.
- **Acceptance:** The worker retry loop never calls `enroll_user`.
- **Priority:** P0

### 2.3 Credential create stays local

- **Do:** Nothing. `create_credential` must not call the door.
- **Acceptance:** `credentials_postgres.rs` keeps its current behavior.
- **Priority:** Complete

## Phase 3 — Adapter only where Phase 0 requires it

### 3.1 Read-back used by the worker

- **Do:** If Phase 0.1 says get is trustworthy, expose it on `MatrixAdapter` for the worker. `MatrixClient::get_user` already exists.
- **Modify:** `matrix/adapter/mod.rs`.
- **Tests:** Wiremock: `action=get` and `user-id`, `Response-Code=0` versus non-zero.
- **Acceptance:** The wrapper does not log the password. A non-zero response code is `ApiError`.
- **Priority:** P0 if 0.1 succeeds, otherwise skip

### 3.2 Card set

- **Do:** Implement only the parameters written in 0.2. If 0.2 says “enrolluser only,” cancel this task.
- **Modify:** `matrix/client/mod.rs`, `matrix/adapter/mod.rs`.
- **Tests:** One wiremock test whose query string equals the note. Reject invalid card data before HTTP, as `set_pin_rejects_invalid_pin_before_http` does.
- **Acceptance:** No parameter that is not in the note.
- **Priority:** P0 if a set exists, otherwise cancelled

### 3.3 Keep Digest and Basic

- **Do:** No change. Do not remove Digest because the guide says Basic.
- **Acceptance:** `digest_challenge_is_answered_without_sending_basic` still passes.
- **Priority:** Complete

## Phase 4 — Durable synchronization engine

This is the first release that completes steps 6–9, 11, and 12 for user provisioning, and step 8 for PIN when 0.3 passed.

### 4.1 `sync_jobs` migration

- **Do:** One row per device operation. Columns: id, device_id, user_id, enrollment_id nullable, operation (`set_user`, `set_pin`, `delete_user`), status (`pending`, `claimed`, `succeeded`, `retry`, `failed`), attempt_count, next_attempt_at, last_error_code, claimed_at, finished_at, created_at, updated_at. One active job per `(device_id, user_id, operation, enrollment_id)`.
- **New files:** `migrations/0016_create_sync_jobs.sql` (next number after `0015`). Repository `database/repositories/sync_jobs.rs`.
- **Depends on:** Nothing in Phase 0 for `set_user` jobs.
- **Tests:** Insert, uniqueness, claim, and a lease expiry that returns the row to `pending`.
- **Acceptance:** Checks reject unknown status and operation values. `last_error_code` is a short code, not the HTTP body.
- **Priority:** P0

### 4.2 Planner

- **Do:** From `user_devices` where `device_users.provisioned_at` is null, enqueue `set_user`. From a pending PIN enrollment, enqueue `set_user` when needed and `set_pin` after it. Do not enqueue `enrolluser`.
- **Modify:** `domains/synchronization/mod.rs`. Add `planner.rs`.
- **Depends on:** 4.1 and 2.1.
- **Tests:** The planner does not call `MatrixAdapter`. Running it twice does not duplicate an active job.
- **Acceptance:** 201 assigned users produce 201 jobs, not `SYNC_TOO_MANY`.
- **Priority:** P0

### 4.3 Worker

- **Do:** An in-process loop beside the event poll in `lib.rs`. At most one claimed chain per device. Global parallelism uses `WorkloadConfig`, not a new pool. Call `set_user` or `set_pin`. On `Response-Code=0`, mark the job succeeded and, for `set_user`, call `mark_provisioned`. On timeout or unreachable, set `retry` and `next_attempt_at` with a capped backoff. On auth failure or `ApiError`, set `failed`. A `claimed` row past its lease returns to `pending`. The worker takes the enrollment gate so a capture is not interrupted.
- **Modify:** `domains/synchronization/service.rs` so `sync_assigned_users` enqueues and wakes the worker instead of performing the HTTP itself. `lib.rs` starts the loop.
- **New files:** `domains/synchronization/worker.rs`.
- **Depends on:** 4.1, 4.2, and the existing adapter.
- **Tests:** Wiremock plus Postgres. Success sets `provisioned_at`. One device’s `ApiError` does not fail another device’s job. Timeout sets `retry`. A stale `claimed` lease runs once after restart. `enrolluser` is never requested.
- **Acceptance:** Steps 7, 9, 11, and 12 in the gap analysis pass for `set_user`. Step 8 passes for PIN when 0.3 passed. Step 10 is part of this change only if 3.1 is included. Otherwise success remains `Response-Code=0` and read-back stays unverified.
- **Priority:** P0

### 4.4 Delete follows the same queue

- **Do:** `users::delete_user` enqueues `delete_user` per device that has a mapping, and deletes the local person only when every such job has succeeded.
- **Modify:** `domains/users/removal.rs`.
- **Depends on:** 4.3 and `MatrixAdapter::delete_user`.
- **Tests:** One door returns a non-zero response code and the local user remains.
- **Acceptance:** The only delete CGI is `users?action=delete&user-id=`, matching `delete_user_sends_documented_users_delete`.
- **Priority:** P1

### 4.5 Sync status UI

- **Do:** Command `list_sync_jobs` filtered by device. `AssignDevicePage` shows pending, retry, failed, and succeeded counts and the last error code. It must not treat `connection_status` as that status.
- **Modify:** `commands.rs`, `src/services/sync.ts`, `src/hooks/useSync.ts`, `src/pages/AssignDevicePage.tsx`.
- **Depends on:** 4.3.
- **Tests:** The failed code is the stable string, not a password and not the CGI body.
- **Acceptance:** Step 13. After restart the failed row is still visible.
- **Priority:** P0

## Phase 5 — Events and health

### 5.1 Keep the HTTP poll

- **Do:** No MSMQ. No TCP client in this phase.
- **Acceptance:** `poll_active_devices` and the cursor tests still pass.
- **Priority:** Complete, aside from 0.4

### 5.2 Persist “needs a person” across restart

- **Do:** When the poll gives up, store that on the device as a flag that is not `connection_status` and not sync status. A later successful probe or poll clears it.
- **Modify:** `domains/events/schedule.rs`. Add a column only if the flag cannot be stored without overloading `connection_status`.
- **Tests:** Restart leaves the flag set. A successful poll clears it.
- **Acceptance:** The flag is not `provisioned_at` and not enrollment status.
- **Priority:** P1

### 5.3 Health probe loop

- **Do:** A slow loop calling `probe_basic_config` for active devices, bounded by `WorkloadConfig`. Update `connection_status` and `last_seen_at` only. Do not enqueue sync and do not move the event cursor.
- **Modify:** `domains/devices/service.rs` or new `domains/devices/health.rs`. Start it from `lib.rs`.
- **Tests:** Probe failure sets offline and does not insert `sync_jobs`. Probe success does not set `provisioned_at`.
- **Acceptance:** An offline door still accepts `create_enrollment`.
- **Priority:** P1

## Phase 6 — Licensing, audit, diagnostics

### 6.1 Audit log

- **Do:** `audit_logs` for create user, create device, set password (the action name only), enqueue sync, and delete user. No ciphertext, PIN, or CGI body.
- **New files:** `migrations/0017_create_audit_logs.sql`. Replace the placeholder in `domains/audit/`.
- **Modify:** Call sites in users, devices, and synchronization. Not the Matrix client.
- **Tests:** Create user writes one row. The row has no password.
- **Acceptance:** `events` and `audit_logs` stay different tables.
- **Priority:** P2

### 6.2 Administrator sign-in

- **Do:** A local verifier in `domains/auth`. Mutating and sync commands require a session. React only displays the result.
- **Depends on:** A product choice of one workstation password versus named users. Ask before coding if that choice is not already made.
- **Tests:** An unauthenticated sync invoke is rejected. An authenticated invoke still cannot see the device password.
- **Acceptance:** Matrix device basic auth is unchanged.
- **Priority:** P2

### 6.3 USB licensing

- **Do:** Implement `domains/licensing` only after the dongle API is chosen. Until then the task stays blocked. A missing key must be a license error, not `MATRIX_UNREACHABLE`.
- **Depends on:** ADR-008. Not on the unrecovered COSEC license code.
- **Tests:** A missing key does not change `connection_status`. `provision_database` still runs.
- **Acceptance:** Matches ADR-008.
- **Priority:** P2, blocked on the API choice

## Phase 7 — Failure recovery and performance

### 7.1 Run the worker tests with the other isolated-Postgres tests

- **Do:** The Phase 4.3 cases run when `TEST_DATABASE_URL` points at an isolated database, same as `tests/users_postgres.rs`. They stay off the default offline `cargo test` if `docs/engineering/testing.md` still requires that.
- **Modify:** `domains/synchronization/live.rs`, or move the cases into `src-tauri/tests/`.
- **Acceptance:** One command shows user push, retry, and lease recovery.
- **Priority:** P0 once Phase 4 exists

### 7.2 Forty-thousand-user bench

- **Do:** An ignored test or a script inserts 40k users and a few devices, plans jobs, and drains a wiremock. Record time, pool waits, and memory. Run it on a low-spec Windows PC before claiming the target.
- **New files:** `src-tauri/tests/scale_ignored.rs`, and a measurement note under `architecture/` after the run.
- **Acceptance:** The note says pass or fail against an agreed time. Without the note, the scale is not supported.
- **Priority:** P1

### 7.3 One physical door regression

- **Do:** A manual script, not CI: create user, register device, create PIN, assign, enrollment row, job drain, read-back if 0.1 passed, disconnect the network, restore, confirm retry, restart the app, confirm the cursor and the job. Card uses `enrolluser` unless 0.2 unlocked set.
- **Acceptance:** Each of the thirteen steps in the gap analysis is marked with the result of this script.
- **Priority:** P0 for the lab, not a CI gate

## Suggested sequence

1. Phase 0.1–0.3 in parallel with Phase 4.1–4.3 for `set_user` only.
2. Phase 4.5 as soon as jobs exist.
3. Phase 2.1 and PIN jobs immediately after 0.3.
4. Phase 3.2 only if 0.2 names parameters.
5. Phase 1 pagination can proceed in parallel. It is not on the critical path of one-door sync.
6. Phase 5 after the worker, so health is not confused with job status.
7. Phase 6 after a lab door has completed 7.3.
8. Phase 7.2 before any statement that 20–40k users are supported.

## Explicitly deferred

| Item | Why |
| --- | --- |
| IIS, Windows services, MSMQ, SQL Server, Oracle | Original product shape. Not required for CGI sync. |
| Monitor UDP and USB-stick provisioning | Protocol unknown. CGI is the door API this product uses. |
| TCP event stream | HTTP poll exists. Add TCP only if 0.4 shows HTTP cannot catch up. |
| Automatic retry of `enrolluser` | Capture needs a person at the reader. |
| Finger, palm, and MxFRSDK matching | Identification is a different store. Matching stays on the door. |
| Firmware upload, visitors, cafeteria, alarms | Out of the first sync release. |
| Replacing the file master key with the OS keychain | ADR-009. No defect found. |
| USB licensing as a blocker for the first sync | ADR-008. The dongle API is not chosen. |
