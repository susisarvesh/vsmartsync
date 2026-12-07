# Implementation gap analysis

**Status:** Audit only. No application code, schema, or dependency was changed.
**Date:** 2026-12-06
**Sources:** `src/` and `src-tauri/` (including tests), migrations, and `matrix-investigation/reports/`. The target diagram in `architecture/target.png` is a reference for section 5, not evidence of what the code does.

Product documents under `docs/` are often behind the crate. Where a doc says a module is still a placeholder and the code and tests say otherwise, this audit follows the code.

## Executive summary

1. **Implemented and verified in code or tests:** local user, device, and credential records; user-to-device assignment; device-scoped Matrix ids (`device_users`); a durable *local* enrollment row; a Matrix HTTP client that treats HTTP 200 plus `Response-Code=0` as success; `users?action=set`, `users?action=delete`, and `user-pin` on that client; physical `enrolluser` capture for card and face paths; an HTTP event poll with a persisted cursor and a bounded wave; AES-256-GCM storage of device passwords and credential secrets.
2. **Partial:** pushing a person onto a door (inline, cap 200, no job row); enrollment (local assignment and live capture are separate, and capture is not a sync job); event collection (HTTP only, in-memory poll tracker); device reachability (updated as a side effect of probe, sync, enroll, or poll, not a health service); lists (SQL caps of 200 or 500, then the UI pages that array).
3. **Missing:** `sync_jobs` and any worker; retry of a failed user or credential push after restart; `set_card` and `credential?action=set`; administrator login; audit log; USB license enforcement; a sync-status screen backed by persisted jobs.
4. **Essential for a first working release:** a PostgreSQL job queue that reuses the existing `set_user` / `set_pin` / `enrolluser` adapter, records each result, retries offline failures, and survives process restart, plus a UI that reads that status. Do not rebuild user, device, or credential CRUD.
5. **What the Matrix investigation establishes:** COSEC 21.8.1 is an on-premises set of IIS sites and Windows services over SQL Server or Oracle. Enrollment capture (`Enroll.exe`) and door upload (Monitor) are different steps. Attendance events use MSMQ. None of that was observed at runtime. It is not the protocol our desktop app should copy.
6. **Still needs hardware or runtime verification:** whether a lab door accepts the guide’s card-set parameters; whether `users?action=get` after `set` shows the user we just wrote; UDP row download and pending-message storage inside Monitor Service; MSMQ retry constants versus the binary; cloud APIs; license-dongle enforcement inside `ACMS_General.dll`.
7. **Implement first:** Phase 0 card-path verification, then the durable job engine (Phase 4) on top of the adapter that already exists. Local CRUD is not the blocker.
8. **Defer:** IIS, Windows services, MSMQ, SQL Server, firmware upload, visitor and cafeteria flows, TCP event streaming, palm and finger template matching, and USB licensing as a gate on first sync. Licensing stays a later Rust module (ADR-008), not a reason to block Postgres setup.

## How status words are used

| Status | Meaning in this audit |
| --- | --- |
| IMPLEMENTED | The behavior is in Rust or React and a test or a direct code path checks it. |
| PARTIALLY IMPLEMENTED | A real path exists and stops short of the requirement. |
| DOCUMENTED ONLY | A doc or ADR describes it. The crate does not do it. |
| NOT IMPLEMENTED | Confirmed absent. |
| UNVERIFIED | Code or a vendor sentence exists, but this repo cannot show it is correct on a door or in the original COSEC process. |

A filename or an architecture box was not treated as implementation.

## 1. Audit of this repository

### Frontend and Tauri boundary — IMPLEMENTED

React calls Rust only through `invoke` in `src/services/`. There is no SQL and no `device.cgi` string in `src/`.

Registered commands are the `generate_handler!` list in `src-tauri/src/lib.rs` (`get_app_info` through `get_poll_status`). Screens: `UsersPage`, `ImportUsersPage`, `AssignDevicePage`, `DevicesPage`, `CredentialsPage`, `EnrollmentsPage`, `AccessLogsPage`, `DashboardPage`.

UI paging is in-memory. `usePagedItems` in `src/lib/paging.ts` slices an array the command already returned. It does not ask Postgres for the next page.

Frontend test: `src/lib/enrollmentPrompt.test.ts` (`twoStepPrompt` only). No component test covers sync status.

### User management — IMPLEMENTED, with a list cap

`domains/users/service.rs`: `create_user`, `list_users`, `update_user`, `activate_user`, `deactivate_user`. `domains/users/import.rs` loads Excel. `domains/users/removal.rs` `delete_user` calls `users?action=delete` on each device that already has the person, and deletes the local row only after every device delete succeeds.

Tables: `users` (`migrations/0001_create_users.sql`, rename in `0006`, identity columns in `0012_user_import_identity.sql`, face photo in `0015_user_face_photo.sql`). Unique `matrix_user_id` and `reference_id`. Status check is `active` or `inactive`.

`UserRepository::list` applies `USER_LIST_LIMIT = 200` (`database/repositories/users.rs`). The UI cannot show person 201.

Postgres tests: `users_create_list_update_activate_deactivate`, `users_reject_invalid_username_and_missing_id`, `users_update_does_not_accept_status_from_caller` in `src-tauri/tests/users_postgres.rs`.

### Device management — IMPLEMENTED for the local record and a probe

`domains/devices/service.rs`: create, list, update, activate, deactivate, `set_device_password`, `test_device_connection`. `domains/devices/scan.rs` probes the local IPv4 subnet.

`devices` (`migrations/0002_create_devices.sql`, alignment in `0007`). Password is `password_ciphertext`. `connection_status` is `unknown`, `online`, or `offline`. Unique `(host, port)`. `DEVICE_LIST_LIMIT = 200`.

Probe is `GET /device.cgi/device-basic-config?action=get` via `MatrixAdapter::probe_basic_config`. Model discovery from `reader-config` is not filled in by the device form. `device_model` stays empty until a later read.

Postgres tests: `devices_create_list_update_password`, `devices_reject_invalid_and_duplicate`.

### Credential management — IMPLEMENTED locally, not provisioned

`domains/credentials/service.rs`: create, list, get, replace value, set status. Types after `migrations/0009_enrolled_credential_types.sql` include `card`, `pin`, and the hardware markers `read_only_card`, `smart_card`, `finger`, `face`, `duress_finger`, `biometric_card`. Values are ciphertext. List responses use a display hint, not the secret.

`credentials` (`migrations/0003_create_credentials.sql`). Unique card digest. At most one `pin` row per user. `CREDENTIAL_LIST_LIMIT = 500`.

No domain function calls `credential?action=set`. `set_pin` exists on the adapter and is not called from sync or from credential create.

Postgres tests: `credentials_create_list_update_deactivate`, `credentials_reject_invalid_user_and_duplicates`.

### Enrollment assignment — IMPLEMENTED as a local row

`domains/enrollments/service.rs` `create_enrollment` checks the user is active, the credential belongs to that user and is active, and the device exists. It inserts `enrollments.status = pending`. It does not call Matrix and does not insert a job.

`enrollments` (`migrations/0004_create_enrollments.sql`). Partial unique index `enrollments_open_credential_device_unique` for `pending`, `active`, and `failed`. `retry_enrollment` is a status transition, not a device call (`enrollments_create_list_cancel_retry_revoke`).

This is the desired assignment. It is not proof the door has the credential.

### Physical enrollment session — PARTIALLY IMPLEMENTED

`domains/enrollments/hardware.rs`:

- `prepare_device_enrollment` requires `user_devices` (`UserNotAssigned`), reads enrollment capabilities, and inserts `enrollment_sessions`.
- `execute_device_enrollment` / `run_capture` allocates `device_users`, calls `MatrixAdapter::set_user`, then `enroll_user`.
- Face sets `enable-fr`. Card-and-face can switch door access mode before capture.
- `persist_capture` writes an active `enrollments` row and a credential marker. Template bytes are not stored. A face JPEG may be stored on the user (`remember_face_photo`).
- `DeviceEnrollmentGate` allows one session per device (`gate.rs` tests).
- Busy reader retries are local (`retry_if_reader_busy`). They are not a persisted job.

`enrollment_sessions` (`migrations/0010_enrollment_sessions.sql`, types extended in `0014_card_face_enrollment.sql`).

Unit tests cover response code 16 and card-type labels (`hardware.rs`). Wire tests cover `enroll_user_sends_documented_type_and_user_id` and `read_card_uses_card_read_write` in `matrix/client/mod.rs`. No test enrolls on a physical door. Hardware success is UNVERIFIED.

### User-to-device assignment — IMPLEMENTED

`user_devices` (`migrations/0008_create_user_devices.sql`). Unique `(user_id, device_id)`. `assign_user_device` does not call the device. Postgres test: `user_can_be_assigned_to_multiple_devices`.

### Device-user identifier mapping — IMPLEMENTED

`device_users` and `device_id_sequences` (`migrations/0005_create_device_users.sql`). Ids are `VS######` and `ref-user-id` starting at `10000001`. `provisioned_at` is set only after `set_user` succeeds.

Postgres tests: `device_users_allocate_idempotent_and_provision`, `device_users_allocate_independently_per_device`, `device_users_concurrent_allocation_is_unique`, `device_users_reject_missing_user_or_device`.

Import can copy `users.matrix_user_id` and `reference_id` onto the mapping (`synchronization/service.rs` `ensure_known_mapping`). A manually created user has those columns null and receives a generated id.

### Matrix HTTP client — IMPLEMENTED for the calls it contains

`src-tauri/src/matrix/client/mod.rs`. All calls are HTTP GET. Paths in code:

| Method | Request the client builds |
| --- | --- |
| `get_device_basic_config` | `/device.cgi/device-basic-config?action=get` |
| `get_reader_config` | `/device.cgi/reader-config?action=get` |
| `set_door_access_mode` | `/device.cgi/reader-config?action=set&door-access-mode=` |
| `get_enroll_options` | `/device.cgi/enroll-options?action=get` |
| `enroll_user` | `/device.cgi/enrolluser?action=enroll&type=&user-id=` plus count fields |
| `users_set` / `users_delete` / `get_user` | `/device.cgi/users?action=set\|delete\|get` |
| `get_credential` | `/device.cgi/credential?action=get&type=2` |
| `get_face_image` | `/device.cgi/credential?action=get&type=6` |
| `read_card` | `/device.cgi/card-read-write?action=read` |
| `get_smart_card_format` / `get_internal_card_format` | `action=get` only. Tests assert no key and no bit-width write |
| `get_credential_counts` | `/device.cgi/command?action=getcount` |
| `get_event_count` | `/device.cgi/command?action=geteventcount` |
| `get_events` | `/device.cgi/events?action=getevent` with rollover, sequence, and batch size |

`evaluate_matrix_response` requires `Response-Code=0` on ordinary bodies. Tests: `http_200_with_nonzero_response_code_is_api_error`, `http_200_without_response_code_is_bad_response`, `success_on_200_with_response_code_zero`. XML basic-config and some count documents are accepted without a response code (`xml_basic_config_without_response_code_is_success`, `count_document_without_response_code_is_success`). That exception is tested. It is not a general “HTTP 200 means success” rule.

Auth: Basic cache, Digest (MD5, qop=auth) because an ARGO FACE unit challenged Digest (`docs/matrix-argo-face-digest-reference.md`). Tests: `cached_basic_session_uses_one_request`, `digest_challenge_is_answered_without_sending_basic`, `auth_sessions_are_not_shared_across_devices`. The COSEC Devices API User Guide v28, as cited in `docs/engineering/api-design.md` and ADR-003, says Basic. Digest support is from a device observation recorded in that note, not from the investigation installer.

There is no `credential?action=set`, no `credential?action=delete`, and no `/device.cgi/tcp-events`. `matrix/mod.rs` states `set_card` and TCP `RPL_EVT` are out of this slice.

### Matrix adapter — IMPLEMENTED for its current methods, incomplete for credential download

`src-tauri/src/matrix/adapter/mod.rs`: `set_user`, `delete_user`, `set_pin`, `enroll_user`, `get_card_credential`, `get_face_image`, `read_card`, `credential_counts`, `event_count`, `device_events`, enrollment capability reads, face-recognition and card-and-face door mode.

`set_user` sends `user-id`, `ref-user-id`, optional `name`, optional `user-active`, optional `enable-fr` (ADR-012). `set_pin` sends `user-id` and `user-pin` and does not send `ref-user-id`. Tests: `set_user_sends_documented_users_set`, `set_pin_sends_user_pin_without_ref_user_id`, `delete_user_sends_documented_users_delete`.

`set_card` is deliberately absent (ADR-011, ADR-012). The guide mentions `card1` / `card2` on `/users` and `/credential?type=2`, and this repo has no worked set example. Inventing the query would violate ADR-003.

`credential_counts` may fall back to `get_user` when `getcount` lacks count fields (`adapter/mod.rs`). Sync does not call `get_user` after `set_user`.

### Synchronization — PARTIALLY IMPLEMENTED

`domains/synchronization/service.rs` `sync_assigned_users`:

- Requires an active device and an existing `user_devices` row.
- Refuses more than `SYNC_USER_LIMIT` (200).
- For each id: `ensure_known_mapping`, `set_user`, `mark_provisioned`.
- One user’s failure does not stop the loop.
- Offline, timeout, and auth failure update `devices.connection_status`. They do not insert a retry row.
- Credentials, enrollment rows, and deletes are not part of this function. Delete is `users::delete_user`, a separate command.

Ignored integration test, wiremock plus Postgres: `assigned_user_is_added_on_the_device`, `inactive_device_is_not_contacted` in `domains/synchronization/live.rs`. `cargo test` does not run them unless `--ignored` and `TEST_DATABASE_URL` are set.

`docs/synchronization.md` still says the module is a placeholder. That sentence is stale. The durable planner in the same document is still DOCUMENTED ONLY.

There is no `sync_jobs` table. `docs/database.md` lists it as planned. Grep of `src-tauri/` finds no `sync_jobs` or `next_attempt_at`.

### Retry, backoff, reconciliation — NOT IMPLEMENTED for sync; PARTIAL for events and enroll

Event poll: `domains/events/schedule.rs` `retry_delay` with jitter. Tests include `retry_delay` coverage in that module’s unit tests. The delay is in memory on `PollTracker`.

Enrollment: short sleep when the reader returns busy. Not durable.

Sync: no backoff. A later manual “Sync assigned” call sends the same `set_user` again. `users?action=set` updates an existing `user-id` according to ADR-012’s reading of the guide, so a repeated user push is the idempotent case. A repeated `enrolluser` is not safe to automate (ADR-005, `docs/system-flow.md`).

No reconciliation job reads `users?action=get` or `getcount` and diffs it to Postgres.

### Event polling and recovery — PARTIALLY IMPLEMENTED

`domains/events/mod.rs` `fetch_device_events` and `poll_active_devices`. Batch size `EVENT_BATCH_SIZE = 5` (`matrix/events.rs`). At most `MAX_BATCHES_PER_FETCH = 20` batches per fetch. Cursor table `device_event_cursors` (`migrations/0011_create_events.sql`). Events are unique on `(device_id, roll_over_count, seq_number)`.

`lib.rs` spawns one loop. Interval and concurrency come from `WorkloadConfig` (`common/workload.rs`): default 4 readers, hard max 40, default 30 seconds. Pool keeps `FOREGROUND_POOL_RESERVE = 3` connections for the window. Tests in `workload.rs` cover clamping.

`PollTracker` is process memory. After restart the loop can continue from `device_event_cursors`. The in-memory failure counts and “needs operator” flags do not survive.

`docs/events.md` says the module is a placeholder. That is stale. TCP `/device.cgi/tcp-events?action=getevent` is described there and in `docs/system-flow.md` as the guide’s stream, with HTTP as the recovery path. TCP is NOT IMPLEMENTED. Whether HTTP catch-up matches a given door’s sequence rules is UNVERIFIED on hardware. Parser tests live in `matrix/events.rs` and `domains/events/mod.rs`.

List cap: `ACCESS_EVENT_LIST_LIMIT = 200`.

### Device health — PARTIALLY IMPLEMENTED

`connection_status` and `last_seen_at` change when a connection test, a user sync, an enrollment, or an event visit succeeds or fails. There is no scheduled health command distinct from the event poll. Dashboard data is whatever those fields currently hold. A door that is quiet and not being polled can stay `unknown`.

### Secret vault — IMPLEMENTED as specified by ADR-009

`common/device_secrets.rs` `SecretVault`: AES-256-GCM, 12-byte nonce, 32-byte key in `~/.vsmart-sync/master.key` (`HOME` or `USERPROFILE`). Same key for device passwords and credential secrets. Tests: round-trip, corrupt blob, missing key (`device_secrets.rs`). ADR-009 forbids the OS keychain. This audit does not recommend replacing it.

Commands do not return ciphertext or plaintext secrets. Card UI may show a stored last-4 hint (`domains/credentials`).

### USB licensing — NOT IMPLEMENTED

`domains/licensing/mod.rs` is a comment that the module is a placeholder. No command, no table, no test. ADR-008 and `docs/licensing.md` say the same, and they say Postgres setup must not wait for a dongle.

### Audit and administrator auth — NOT IMPLEMENTED

`domains/audit/mod.rs` and `domains/auth/mod.rs` are placeholders. No `audit_logs` migration. Tracing is JSON logs of command names and error codes, not an audit trail. Device passwords are not written in the sync failure log (`synchronization/service.rs` logs `code`, not the password).

### Database constraints and indexes — IMPLEMENTED for current tables, absent for jobs

Present and cited above: user and device checks, credential uniqueness, enrollment open-pair uniqueness, device-user uniqueness, event sequence uniqueness, list indexes on credentials, enrollments, events (`0013_events_recent_idx.sql`).

Not present: `sync_jobs`, a keyset index for user pages past 200, a benchmark at 20–40k rows.

`connects_and_runs_migrations` in `src-tauri/tests/postgres_foundation.rs` checks that migrations apply on an isolated database.

### Diagnostics — PARTIALLY IMPLEMENTED

`get_poll_status` exposes the in-memory poll snapshot. Sync returns `SyncUsersResult` (`synced` and `failed` vectors) for that call only. `AssignDevicePage` uses `useSyncAssignedUsers` (`src/hooks/useSync.ts`), which invalidates the assignment query and does not store a history.

### Stale documents (do not treat as the crate)

| Document | What it still says | What the code does |
| --- | --- | --- |
| `docs/features.md` closing section | No MVP feature is implemented | Users, devices, credentials, enrollment, a user push, and event poll exist |
| `docs/synchronization.md` | Module is a placeholder | `sync_assigned_users` exists; jobs do not |
| `docs/events.md` | Module is a placeholder | HTTP poll and `events` table exist |
| `docs/architecture/overview.md` | Domain services and adapter are planned | Both exist for the slices above |
| `docs/architecture/module-boundaries.md` | `set_card`, enroll, and events are deferred on the adapter | Enroll and events are on the adapter; `set_card` is still deferred |
| `docs/matrix-integration.md` | `device_users` not implemented | Migration `0005` and postgres tests exist |

## 2. Original Matrix COSEC, from the investigation

The investigation is static. Cabinets were read. Installers and services were not started. No door traffic was captured. No cloud session was used. Confidence labels below follow `reports/evidence-and-unknowns.md`.

The vendor CGI guide used by *this* repository is COSEC Devices API User Guide v28 (30 October 2025), cited from `docs/engineering/api-design.md` and the ADRs. That PDF is not in `matrix-investigation/`. CGI sentences below are from those project docs, which quote the guide, and are marked as vendor documentation rather than installer evidence. Where the guide text is not copied into the repo, the field is UNVERIFIED rather than invented.

### Master Service

**Evidence:** Installer and guide. `MasterServiceHost.exe` is the host next to an `InstallUtil` action (`reports/architecture-report.md`, `reports/service-map.md`). The installation guide says Admin Portal is given a Master Service address and then reaches the database through that service. Default ports in the guide: 15001 and 15010. Not observed listening.

**Our app:** We do not need a separate Master process. PostgreSQL in the desktop process is the system of record (ADR-001, ADR-002). Device delete and user push already talk to doors from this process.

### Enroll utility and Enroll Service

**Evidence:** Enroll User Manual, paraphrased in `reports/user-enrollment-flow.md`. The utility searches users that already exist in COSEC Web. It captures finger, palm, card, photo, or signature. Upload to panels is a later Monitor step (manual chapter 2). `EnrollServiceHost.exe` type `EnrollWinService` stops on port, settings, FIPS, license, upgrade, and master-down strings. Method bodies are renamed. Face SDK copy-into-Enroll-Service is in the services guide. Not a runtime trace.

**Our app:** Keep the split the manual already has: local person first, capture second, door update third. We already do person create, `enrolluser` capture, and a separate user `set`. We should not add Enroll Service as a Windows service. We still need a durable push of the result.

### Monitor Service and Monitor utility

**Evidence:** Monitor User Manual via `reports/device-enrollment-flow.md` and `reports/synchronization-architecture.md`. Operator actions include synchronize credentials and upload configuration as New or All. New means changes since last upload or since the device went offline, whichever is later (manual page 36). That cursor column was not opened. Offline carry is a FAT32 stick, one folder per MAC. `MonitorService.exe` contains UDP message enum names (`MSG_ACK`, `MSG_NAK`, `WRI_ROW_ACK`, `DWN_OVR_ACK`) and pending-message names (`FetchPendingMsg`). Where pending work is stored is unknown (`reports/evidence-and-unknowns.md`). A WCF client endpoint `net.tcp://localhost:7997/...` is in config with security mode None. It was not observed. Guide device ports 11000 and 11009 were not observed.

**Our app:** Need the *responsibility* (desired state versus door, per-device cursor, retry when offline, restart). Do not implement UDP, port 7997, or USB stick folders unless a later hardware test shows `device.cgi` cannot do the job. Our doors are integrated with `device.cgi`, which the investigation did not reverse.

### Identification Service

**Evidence:** `SQLScripts_1.xml` from the Identification MSI (`reports/user-enrollment-flow.md`). Tables `Mx_UserFPTemplateIS`, `Mx_UserPalmTemplateIS`, `Mx_UserFaceTemplateIS` with template columns and `IsSyncWithDb` default 1. `Mx_UserMst` is a name without a `CREATE TABLE` in the files that were opened. MxFRSDK exports are confirmed on the SDK DLL (`reports/device-integration.md`). Which process loads it is only partly narrowed (Identification strings plus the services guide telling the operator to copy the SDK into Enroll Service).

**Our app:** Do not store finger or palm templates and do not link MxFRSDK in the first release. Face capture today stores a display JPEG, not a 2048-byte template. Matching stays on the door. UNVERIFIED: whether every door model matches on-device.

### COSEC Web and Admin Portal

**Evidence:** IIS virtual directories `COSEC`, `COSECADMIN`, `COSECVisitor` from MSI custom actions (`reports/architecture-report.md`). Guide URLs `localhost/cosec`, `localhost/cosecadmin`, `https://localhost/COSECVisitor/`. `api.svc` names factory `cosecapi.factory.CombinedAuthenticationHostFactory`. Operations were not in the extracted file. Root `Web.config` that was recovered is the Razor views config, not the service contract.

**Our app:** Do not host IIS. React screens replace the operator UI for users, devices, credentials, and events. Admin login is still missing and is our own account, not Matrix basic auth.

### Database

**Evidence:** Guide: SQL Server 2008 R2 or later, or Oracle 10g–21c (`reports/architecture-report.md`). `*DbStructure.xml` files that were extracted are language datasets, not the user schema (`reports/evidence-and-unknowns.md`). SQLite files in Integrate are local stores, not the server database.

**Our app:** PostgreSQL is already the system of record (ADR-015). Do not add SQL Server or Oracle.

### Credential enrollment versus user provisioning versus sync

**Evidence class: vendor documentation in this repo, plus installer manuals.**

From `docs/system-flow.md`, citing the Devices API guide:

- Enrollment session: `GET /device.cgi/enrolluser?action=enroll`. The guide says this sends the capture command. It does not return the template in that response.
- Credential provisioning: `GET /device.cgi/credential?action=set|get|delete`. Parameters for `set` of a card are not reproduced as a worked example in ADR-012. Status of the card set payload: UNVERIFIED.
- User provisioning: `GET /device.cgi/users?action=set` with `user-id` and `ref-user-id` for create. `user-pin` is a separate set on an existing user (ADR-012).

From the manuals: creating the person, capturing the credential, and uploading to the door are three steps. Our code matches that split, except the upload of card or PIN bytes is not implemented, and the user upload is not durable.

### Event polling and recovery

**Evidence:** Two different mechanisms.

- Original software: `EventProcessor.exe` reads private MSMQ queues whose names contain `mxatdqueue_` (`reports/synchronization-architecture.md`). Strings include requeue after post failure. The services guide says one immediate retry plus three retries at 2000 ms, then Monitor Service processes events itself. Those numbers were not found as constants in the obfuscated binary. Restart continues whatever MSMQ still holds (`StartProcessingExistingQueues`). Not observed.
- Door HTTP API, from `docs/events.md` and `docs/system-flow.md` citing guide v28: `command?action=geteventcount` and `events?action=getevent`. Missed TCP events must be re-requested on HTTP, not on the TCP port. Our client implements the HTTP pair. TCP is absent. Hardware catch-up is UNVERIFIED.

### Error handling and licensing

**Evidence:** Enroll Service stop strings for license, FIPS, master down, and port in use (`reports/user-enrollment-flow.md`, failure matrix). Installation guide and `LicMode` name a dongle, a device-held license, or a virtual license manager (`reports/architecture-report.md`). Enforcement code was not disassembled on purpose (`reports/evidence-and-unknowns.md` unknown 9). No license key is in the reports.

**Our app:** USB licensing is our product rule (ADR-008), independent of Matrix login and independent of “door offline.” It is not implemented. Do not copy dongle checks from the unrecovered `ACMS_General.dll`.

### What the investigation does not know

Experiments still required, none of which were run:

1. On a lab door, confirm `users?action=get` returns the user written by `users?action=set`, including `user-active` and `name`.
2. On that door, capture one card with `enrolluser` and then `credential?action=get&type=2`, and compare the body to the card fields the adapter already parses. Do not invent `action=set` until that body, or a guide example, shows the set parameters.
3. Confirm whether `user-pin` on `users?action=set` is enough to open a PIN door without `credential?action=set`.
4. Confirm `getevent` sequence rules across a reboot (rollover and seq). The cursor math is unit-tested, not hardware-tested.
5. Do not block the desktop design on Monitor UDP or MSMQ. Those are original-software internals and are the wrong transport for this product unless CGI is shown to be insufficient.

## 3. Implementation matrix

| Feature/component | Original Matrix responsibility | Current implementation | Evidence | Missing work | Priority |
| --- | --- | --- | --- | --- | --- |
| React and Tauri boundary | IIS Web and Admin Portal for operators. Service contracts unread. | IMPLEMENTED. UI uses Tauri `invoke` only. | `src/services/*`, `src-tauri/src/lib.rs` handler list | None for the boundary. Auth screen is a separate row. | P2 |
| User management | Person is created in COSEC Web, then selected in Enroll. Schema columns unknown. | IMPLEMENTED for local CRUD, import, activate, and delete-including-doors. List stops at 200. | `domains/users/service.rs`, `removal.rs`, `tests/users_postgres.rs`, `USER_LIST_LIMIT` | Keyset pagination past 200. Group and attendance policy are out of scope. | P1 |
| Device management | Monitor registers doors (IP, MAC, type, firmware, connected/disconnected/unknown). Protocol unread. | IMPLEMENTED local record, password, subnet scan, basic-config probe. List cap 200. Model field not filled from reader-config. | `domains/devices/service.rs`, `scan.rs`, `tests/devices_postgres.rs` | Health is a side effect. No firmware upload (do not add). | P1 |
| Credential management | Templates live in Identification SQL and are uploaded later by Monitor. | IMPLEMENTED local card and PIN secrets and hardware type markers. Not pushed by sync. | `migrations/0003`, `0009`, `domains/credentials/service.rs`, `tests/credentials_postgres.rs` | PIN push via existing `set_pin`. Card set remains blocked. | P0 for PIN job; P0 verify for card |
| Enrollment assignments | Not a separate named table in the files that were opened. Upload is a Monitor step. | IMPLEMENTED `enrollments` pending/active/failed/cancelled/revoked. No device call. | `enrollments/service.rs`, `tests/enrollments_postgres.rs` | Creating a row must enqueue sync work once jobs exist. Do not rebuild the table. | P1 |
| Physical enrollment sessions | `Enroll.exe` capture, then Monitor upload. `enrolluser` is the CGI capture command in guide v28. | PARTIALLY IMPLEMENTED. Session row, `set_user`, `enrolluser`, persist marker. No hardware test. | `enrollments/hardware.rs`, `enrollment_sessions`, client test `enroll_user_sends_documented_type_and_user_id` | Lab confirmation. Do not auto-retry `enrolluser`. | P0 verify, P2 product |
| Matrix HTTP client | Original software uses UDP and WCF, not this client. CGI is the door API in guide v28. | IMPLEMENTED for the GET methods listed in section 1. | `matrix/client/mod.rs` tests | `credential?action=set` only after a verified example. No TCP client until HTTP catch-up is shown to be insufficient. | P0 verify |
| Matrix adapter and response parsing | Not in the installer as a documented CGI client. | IMPLEMENTED `Response-Code=0` rule with tested XML/count exceptions. Adapter methods match the client. | `evaluate_matrix_response`, adapter tests | Read-back helper used by the worker. No invented card set. | P0 |
| Device-user identifier mapping | `UserID` nvarchar(15) and `AdlUserID` numeric(8) on identification templates. Main `Mx_UserMst` columns unknown. | IMPLEMENTED `VS######` / ref id, unique per device, `provisioned_at`. | `migrations/0005`, `tests/device_users_postgres.rs` | None for allocation. Worker must keep using it. | Complete |
| Synchronization planning | Monitor “New” versus “All”, per device, cursor not opened. No single sync CGI in the guide (ADR-005). | NOT IMPLEMENTED as a planner. Operator presses sync for chosen user ids. | `sync_assigned_users` | Diff desired enrollment and user rows into `sync_jobs`. | P0 |
| Durable synchronization jobs | Pending-message names exist. Store unknown. MSMQ is for attendance, not proven for credential download. | NOT IMPLEMENTED. | No `sync_jobs` migration | Table, claim, worker, restart. | P0 |
| Retry and backoff | Guide text for MSMQ: 1 + 3 times at 2000 ms, not found in the binary. UDP NAK names only. | NOT IMPLEMENTED for sync. In-memory for event poll. | `schedule.rs` `retry_delay`; sync has no retry column | Job `next_attempt_at` and a cap. Do not copy 2000 ms as if it were verified CGI behavior. | P0 |
| Partial failure and reconciliation | New upload is per device. One event family can fail without a shown rollback of another. | PARTIAL. Sync loop continues after one user error and returns `failed[]`. Nothing is stored. No read-back. | `synchronization/service.rs` | Persist per-item result. Optional `users?action=get` read-back after set. | P0 |
| Event polling and recovery | MSMQ `mxatdqueue_*`, restart drains remaining queues. HTTP getevent is the guide’s catch-up. | PARTIAL HTTP poll, persisted cursor, no TCP. | `events` table, `device_event_cursors`, `poll_active_devices` | Keep HTTP. Do not add MSMQ. Hardware sequence test. | P1 |
| Device health monitoring | Monitor status bar: connected, disconnected, unknown. Not packet-captured. | PARTIAL `connection_status` updated by other calls. | `devices.connection_status` | A bounded probe that does not mean “sync succeeded”. | P1 |
| Secret vault | Device login fields exist as names in Monitor Service. Values were not read. Crypto in `ACMS_General.dll` was not disassembled. | IMPLEMENTED AES-256-GCM file key. | `common/device_secrets.rs`, ADR-009 | None. Do not move the key to the OS store without a new ADR. | Complete |
| USB licensing | Guide and `LicMode`: dongle, device license, or virtual license. Enforcement not analyzed. | NOT IMPLEMENTED. Placeholder module. | `domains/licensing/mod.rs`, ADR-008 | Design the check in Rust later. Do not block sync on it. | P2 |
| Database constraints and indexes | Server schema not extracted. | IMPLEMENTED for current tables. No job table. List queries are capped, not keyset-paged. | Migrations `0001`–`0015` | `sync_jobs` indexes. User keyset. No claim of 40k support. | P0 for jobs, P1 for paging |
| Diagnostics and audit logging | Original audit screens were not captured. | NOT IMPLEMENTED as an audit log. Poll status is in-memory. Sync result is one response. | `domains/audit/mod.rs`, `get_poll_status`, `useSync.ts` | Audit of operator actions. Job status query for the UI. | P1 status, P2 audit |
| Testing and performance validation | No runtime tests in the investigation. | Unit and Postgres tests for CRUD and wiremock CGI. Sync live tests are `#[ignore]`. No 40k benchmark. | `src-tauri/tests/*`, `matrix/client` tests, `synchronization/live.rs` | Run ignored tests in CI against isolated Postgres. Bench list and job drain. One lab door. | P0 lab, P1 bench |

## 4. The thirteen-step flow

| Step | Status | What the code does | API if this step is still open |
| --- | --- | --- | --- |
| 1. Create a user locally | IMPLEMENTED | `create_user` / `register_user` / `import_users`. No CGI. | None |
| 2. Register a Matrix device | IMPLEMENTED | `create_device` stores host, port, username, encrypted password. Probe is optional via `test_device_connection`. | `GET /device.cgi/device-basic-config?action=get` for the probe only |
| 3. Create a card or PIN credential | IMPLEMENTED locally | `create_credential` writes ciphertext. The door is not called. | None for the local row |
| 4. Assign credential and user to a device | PARTIALLY IMPLEMENTED | Two different rows: `assign_user_device` (person on a door) and `create_enrollment` (credential + person + door, status `pending`). Neither calls the device. Hardware enroll requires the person assignment and does not require the pending enrollment row. | None |
| 5. Persist the enrollment assignment | IMPLEMENTED | `enrollments` insert. Unique open pair. Cancel, retry, and revoke change status only. | None |
| 6. Generate synchronization work | NOT IMPLEMENTED | No planner. The operator must call `sync_assigned_users` with explicit ids. Enrollment insert does not enqueue anything. | None (application table) |
| 7. Ensure the user exists on the device | PARTIALLY IMPLEMENTED | `sync_assigned_users` and `run_capture` call `set_user` then, on sync, `mark_provisioned`. Cap 200. Not durable. Success is `Response-Code=0`, not a following get. | `GET /device.cgi/users?action=set` with `user-id`, `ref-user-id`, optional `name`, `user-active`. Read-back would be `action=get&user-id=`. Get-after-set is UNVERIFIED on hardware. |
| 8. Apply the supported credential operation | PARTIALLY IMPLEMENTED | Physical capture uses `enrolluser`. PIN `set_pin` is implemented on the adapter and not used by create or sync. `credential?action=set` and `set_card` are absent. | Capture: `GET /device.cgi/enrolluser?action=enroll&type=&user-id=`. PIN, if the lab confirms it: `GET /device.cgi/users?action=set&user-id=&user-pin=` on an existing user (ADR-012). Card set: do not invent parameters. |
| 9. Record the device operation result | PARTIALLY IMPLEMENTED | Sync returns `synced` / `failed` in the command response and sets `provisioned_at` only on success. Enrollment session status is stored. There is no job result row. A crash after HTTP success and before `mark_provisioned` can be retried with `set_user` (update semantics). A crash during `enrolluser` must not be retried blindly. | None |
| 10. Verify device-side state | NOT IMPLEMENTED for sync. PARTIAL for capture. | Sync does not call `get_user`. Capture uses `command?action=getcount` and sometimes `credential?action=get` to see whether the count increased. That is not a general verifier. | `users?action=get`, `command?action=getcount`, `credential?action=get&type=2` or `type=6`. Semantics of a complete card body are UNVERIFIED. |
| 11. Retry after offline or network failure | NOT IMPLEMENTED for sync | The loop records `MATRIX_TIMEOUT`, `MATRIX_UNREACHABLE`, or `MATRIX_AUTH_FAILED` and continues other users. Nothing is scheduled later. Auth failure is classified with offline and should not be retried forever. | Same `users?action=set` for the user push, only while the saved error is timeout or unreachable. |
| 12. Recover unfinished work after restart | NOT IMPLEMENTED for sync. PARTIAL for events. | No job table. Event cursor is in `device_event_cursors`, so the next poll can continue. `PollTracker` resets. An enrollment session row can remain `starting` with no worker to finish it. | None until jobs exist |
| 13. Show accurate synchronization status | NOT IMPLEMENTED | `useSyncAssignedUsers` shows the result of that click. There is no persisted per-device, per-user status. `connection_status` is reachability, not sync state. `provisioned_at` means the last successful `set_user`, not “credentials match.” | None |

Distinctions that the current code already gets right, and that a job worker must keep:

- Local `users` insert is not `users?action=set`.
- `enrollments` pending is not `enrolluser`.
- HTTP 200 with a non-zero `Response-Code` is `ApiError` (`http_200_with_nonzero_response_code_is_api_error`).
- `provisioned_at` is not a read-back of the door.
- `connection_status = online` is not “sync succeeded.” Sync sets online if any user in the batch succeeded, even when others failed.

## 5. Target architecture changes

The target diagram’s boxes match this table. The Rust modular monolith stays. No IIS, Redis, Kubernetes, or extra web server.

| Current design | Required change | Reason | Dependencies | Acceptance criteria |
| --- | --- | --- | --- | --- |
| [KEEP] React to Tauri `invoke` only | None | The boundary is already enforced. | None | A search of `src/` still finds no `device.cgi` and no Postgres connection string. |
| [KEEP] Users, devices, credentials, `user_devices`, `device_users`, `enrollments` tables and services | Do not rewrite CRUD. | Postgres tests already cover create, invalid input, and uniqueness. | None | Existing `src-tauri/tests/*_postgres.rs` still pass. |
| [KEEP] AES-256-GCM file vault | None, unless a later ADR says otherwise. | ADR-009. Tests cover corrupt and missing keys. No defect found in this audit. | None | Secrets still absent from command responses and logs. |
| [KEEP] Matrix client and adapter methods that exist | Add calls only for operations the worker needs and the guide or a lab capture supports. | Rebuilding the client would discard Digest handling and response-code tests. | Phase 0 for card set | `set_user`, `set_pin`, `delete_user`, `enroll_user`, and `get_events` tests still pass. |
| [KEEP] One in-process worker budget (`WorkloadConfig`) | Reuse the same ceiling for sync jobs. Default concurrency 4. | A second unbounded pool would exhaust the local Postgres pool. | Job table | A test shows at most one mutating job chain per device, and poll concurrency still clamps at 40. |
| [MODIFY] `sync_assigned_users` inline HTTP | It should enqueue jobs and, if the operator asked to sync now, kick the worker. It should not be the only record of the attempt. | Cap 200, no restart, no credential step. | `sync_jobs` | After a forced process stop mid-batch, remaining ids are still `pending` and are sent on the next start. `set_user` is not duplicated into a second code path. |
| [MODIFY] `create_enrollment` | After the local insert, enqueue a job for that triple when the credential type has a known device operation. | The row is the desired state and today nothing reads it for sync. | Job types for PIN versus capture | Inserting a pending enrollment creates one job. Cancelling the enrollment cancels a job that has not started. |
| [MODIFY] User and device list queries | Keyset pagination instead of `LIMIT 200` as the only page. | 20–40k people cannot be administered through the first 200 rows. | UI page token | A test inserts more than 200 users and reads them in order without loading the full table into the WebView at once. |
| [MODIFY] Event poll | Keep the cursor. Persist “needs operator” if the operator must act. Do not treat poll failure as a sync failure. | Restart already continues the cursor. The UI flag does not. | None for the cursor | Killing the process does not move `device_event_cursors` backward. |
| [ADD] `sync_jobs` and a bounded worker | Pending, claimed, succeeded, retry, failed. Claim with a lease so a crash returns the row to pending. | ADR-005. The investigation did not find a safe store to copy. | Adapter methods already present | See roadmap Phase 4 tests. |
| [ADD] Device health probe on a timer | Separate command and status from sync result. | Reachability is not sync. | `probe_basic_config` | A door marked offline still accepts a local enrollment row. A successful probe does not set `provisioned_at`. |
| [ADD] Sync status in the UI | Read job rows. Do not infer status from `connection_status`. | Step 13 of the flow. | Jobs | The screen shows pending, retry, and last error code per device and user. |
| [ADD] Audit log of operator actions | Who created a user, who started sync. Not device access events. | `domains/audit` is empty. Device `events` are a different log. | Users exist | An audit row is written without secrets. |
| [ADD] Administrator sign-in | Local account in Rust. | Placeholder only. Not required to prove sync on a lab door. | After the job engine if a single trusted workstation is acceptable for the lab | Unauthenticated sync is rejected once this phase is on. |
| [ADD] USB license check in `domains/licensing` | Rust only. UI shows present or missing. | ADR-008. Investigation did not recover enforcement logic. | A chosen dongle API, which is still unknown | Missing key blocks protected commands and does not mark devices offline. Postgres setup still runs. |
| [REMOVE] Nothing that already works | Do not delete CRUD, the vault, the event cursor, or the CGI client. | No unused parallel stack was found. | None | n/a |
| [REMOVE] COSEC IIS, Windows services, MSMQ, SQL Server, UDP download | Do not introduce them. | Installer evidence describes that product. It is not a requirement for a desktop CGI client. | None | The repo still has one Rust crate and one local Postgres. |
| [VERIFY] Card `credential?action=set` or `card1` on `/users` | No code until a guide example or a captured successful set exists. | ADR-012. | One lab door | A written note of the exact query that returned `Response-Code=0`, or a decision that card enroll stays `enrolluser` only. |
| [VERIFY] 20–40k rows on a low-spec Windows PC | Measure. Do not claim. | List cap and lack of a bench. | Phase 4 worker | A recorded run: row counts, poll concurrency, job drain time, Postgres CPU. |
| [VERIFY] HTTP event catch-up across a door reboot | Cursor math is unit-tested only. | Guide says missed TCP events are recovered by HTTP. TCP is not implemented. | Lab door | After a reboot, the next poll does not skip or duplicate a fixture event. |

## 6. Performance and security

### Scale

Not supported by measurement. The schema can hold 40k `users` rows. The product cannot operate them yet:

- `USER_LIST_LIMIT`, `DEVICE_LIST_LIMIT`, `USER_DEVICE_LIST_LIMIT`, and `ACCESS_EVENT_LIST_LIMIT` are 200. `CREDENTIAL_LIST_LIMIT` and the enrollment max are 500. The UI then pages that array (`usePagedItems`).
- `SYNC_USER_LIMIT` is 200 per call, and the call is synchronous HTTP.
- Event poll default is 4 devices at a time. That bound is appropriate for a small PC and is not a user-count bound.
- Indexes that exist help enrollment lists and event sequences. They do not create a keyset for `users ORDER BY created_at DESC` past the hard limit.
- Required before any scale claim: keyset pagination, job batching under the existing pool reserve, one mutating chain per device, and a benchmark that inserts 40k users and drains a job backlog on Windows hardware representative of the target PC. Until that run exists, the capacity is a target, not a result.

### Security

| Control | Finding |
| --- | --- |
| Device password and PIN/card at rest | AES-256-GCM. Keep. |
| Secret exposure | Commands return hints and error codes. Sync logs the failure code, not the password. Keep that rule in the worker. |
| HTTP authentication | Basic and Digest. Authorization is per host and username (`auth_sessions_are_not_shared_across_devices`). Guide text says Basic only. Both are implemented because a real ARGO FACE challenged Digest. |
| Response handling | Non-zero `Response-Code` is not success. Keep that in the worker. |
| Logging | JSON tracing. No audit trail. |
| Licensing | Not enforced. Documented as acceptable until the licensing phase. |
| Integrity | Foreign keys and checks on users, devices, credentials, enrollments, device users, and events. Job table does not exist yet, so a crash cannot be repaired from the database. |
| Delete | Local user row is removed only after every device `users?action=delete` succeeds (`removal.rs`). Keep that order in any job-based delete. |

## 7. Missing evidence (do not guess)

| Topic | Why it is open |
| --- | --- |
| Card set query parameters | ADR-012: no worked example. |
| `users?action=get` as a verifier | Client method exists. Sync does not use it. No lab transcript in this repo. |
| Monitor pending-message store | Names only. Restart safety of original credential download is unknown. |
| UDP retry after a lost ack | Enum names only. |
| MSMQ 2000 ms retry | Services guide. Not found in the binary. |
| `Mx_UserMst` columns | Name only. |
| `api.svc` operations | Factory name only. |
| Cloud API | No session. |
| COSEC license enforcement | Types named, not disassembled. |
| This app at 40k users | No benchmark. |
| This app on a physical door for enroll and getevent | No hardware test in the tree. |
