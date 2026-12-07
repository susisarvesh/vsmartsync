# Matrix read-back and ambiguous write outcomes

**Status:** Investigation only. No production code changed. No device was contacted.

**Scope:** `set_user` and `set_pin` as the durable sync worker executes them today. Card, face, `enrolluser`, and `delete_user` are out of scope except where a documented read might be mistaken for a verifier of those two writes.

**Guide used:** COSEC Devices API User Guide, Version 28 (30 October 2025), as quoted by documents in this repository. The PDF itself is not under `Matrixcosec/`, `Downloads/`, or `Downloads/matrix-investigation/`. Statements below are limited to those local quotations and to the client that implements them. Where the PDF text is not reproduced, the behavior is **REQUIRES MATRIX DOCUMENTATION VERIFICATION**.

## Sources searched

| Source | What it contains for this question |
|---|---|
| `docs/matrix-integration.md` | The local summary of guide v28: URL shape, auth, users, credentials, `getcount`. |
| `docs/engineering/api-design.md` | CGI URL shape and the rule that the client does not invent request types. |
| `docs/architecture/decisions/ADR-003-matrix-integration.md` | Facts come from guide v28. Unknown behavior is not invented. |
| `docs/architecture/decisions/ADR-011-matrix-client-foundation.md` | Success is HTTP success and `Response-Code=0`. Auth handshake. |
| `docs/architecture/decisions/ADR-012-matrix-adapter-set-user-pin.md` | Exact `set_user` and `set_pin` query fields. |
| `docs/synchronization.md`, section “Idempotency (planned)” | User `set` against an existing `user-id` updates that user. |
| `docs/matrix-argo-face-digest-reference.md` | Lab Digest challenge on one ARGO FACE. Not a user-get transcript. |
| `architecture/IMPLEMENTATION_ROADMAP.md`, Phase 0.1 and Phase 4.3 | Get-after-set is required before the worker may trust a read. Worker success stays `Response-Code=0`. |
| `docs/engineering/matrix-readback-lab.md` | Phase 0.1 was attempted and stopped. The local `devices` table has no rows, and no unused `user-id` was approved. No set or get was sent. |
| `architecture/IMPLEMENTATION_GAP_ANALYSIS.md`, “What the investigation does not know”, item 1, and step 10 | `users?action=get` after `set` is unverified on hardware. |
| `Downloads/matrix-investigation/reports/` | No match for `users?action=get`, `user-pin`, or read-back. |
| `Downloads/matrix-investigation/evidence/guide-hits/` | Admin, Monitor, Services, and Enroll manuals. No `device.cgi` user get or `user-pin`. |
| `src-tauri/src/matrix/client/mod.rs` `get_user` | Implemented get. The comment describes a guide sample; the sample body is not stored in the repo. |
| `src-tauri/src/domains/synchronization/worker.rs` | Current timeout policy. No read after the write. |
| `src-tauri/src/domains/synchronization/retry.rs` | Explicit retry does not call Matrix. |

The gap analysis still says `sync_jobs` is absent. That sentence is stale. The worker and the explicit retry exist. The hardware gap it names for get-after-set is still open.

## What the worker writes

Both operations are `GET /device.cgi/users?action=set`. ADR-012 and `docs/matrix-integration.md` (“Currently relevant API areas”) are the local record of the guide.

| Worker operation | Query fields the adapter sends | What the adapter treats as success |
|---|---|---|
| `set_user` | `user-id`, `ref-user-id`, and, when present, `name`, `user-active`, `enable-fr` | HTTP success and `Response-Code=0`. The adapter drops the body. |
| `set_pin` | `user-id` and `user-pin` only. No `ref-user-id`. | Same `Response-Code=0` rule. |

`set_pin` is documented as an update of an existing Matrix user. Empty `user-pin=` is documented as clearing the PIN (ADR-012). Creating a user requires both `user-id` and `ref-user-id` (`docs/matrix-integration.md`, Users row).

The worker sends `enable-fr` only when the caller sets it. The sync path passes `enable_fr: None`, so a sync `set_user` does not send that field (`worker.rs` `prepare`).

`docs/synchronization.md` (“Idempotency (planned)”) says a user `set` against an existing `user-id` updates that user, citing the guide. The worker comment uses that reading to retry a timeout by sending the same fields again. This repository does not contain the guide paragraph, and it does not contain a statement that fields omitted from the query are left unchanged. Repeating `set_pin` therefore has a documented intent (set `user-pin` on an existing user) and no local proof that a second identical `user-pin` is a no-op, or that other user fields survive a PIN-only set. Retry of the write is the current policy. It is not proof that the lost response had already applied.

## Documented reads that could see a user

### 1. User record — `GET /device.cgi/users?action=get`

**Where documented**

- `docs/matrix-integration.md`, “Currently relevant API areas”, Users row: `/device.cgi/users` supports `get`, `set`, and `delete`. `delete` removes the user and that user’s credentials. The row does not list get parameters or a response sample.
- `docs/matrix-integration.md`, “How the vendor API works”: GET with arguments in the URL; body is text by default, or XML when `format=xml`; special characters `& ' " < > # % ;` are forbidden in values.
- `docs/engineering/api-design.md`, “Device API”: same URL shape. Default port in the guide is 80. Auth is HTTP basic auth to the device.
- `architecture/IMPLEMENTATION_GAP_ANALYSIS.md`, step 10: the candidate verifier is `users?action=get` with `user-id`. Get-after-set is **UNVERIFIED** on hardware. The same file, “What the investigation does not know”, item 1, asks a lab to confirm that get returns the user just written, including `user-active` and `name`.
- `architecture/IMPLEMENTATION_ROADMAP.md`, Phase 0.1: the required evidence is a redacted transcript of `users?action=set` then `users?action=get` for the same `user-id`, quoting `Response-Code` and the fields that came back.
- `docs/engineering/matrix-readback-lab.md`: that transcript was not collected. The local `devices` table had no rows, and no approved unused `user-id` was named, so the door was not contacted.

**What the client sends** (`client/mod.rs` `get_user`)

```text
GET /device.cgi/users?action=get&user-id=<matrix user id>&format=text
```

Timeout is 30 seconds (`REQUEST_TIMEOUT`). The client does not retry. The password is not logged.

**What the client accepts as success**

Ordinary Matrix success is HTTP 2xx and `Response-Code=0` (ADR-011). `get_user` adds a second acceptance: HTTP 2xx whose body contains `user-index=` or `<user-index>`, even when `Response-Code` is absent. The function comment says the guide sample is a field list (`user-index=`) rather than only `Response-Code=0`. That sample is not copied into this repository. A body that merely contains the substring is not a comparison of `user-id`, `ref-user-id`, `name`, or `user-active`.

The returned value is the raw body. The comment says card numbers in that body are not logged. Nothing in the local guide quotations says whether `user-pin`, `card1`, or `card2` are included. The sync worker does not call `get_user`.

**Authentication**

Guide v28, as quoted in `docs/matrix-integration.md` and ADR-011: the device requests HTTP Basic. Username is the device account; password is the password set on the device.

ADR-011 and `docs/matrix-argo-face-digest-reference.md`: one lab ARGO FACE (firmware V01R25.02) answered `device-basic-config?action=get` with Digest (`algorithm=MD5`, `qop=auth`). The shipping client answers Digest or Basic from the challenge (`client/mod.rs` module comment). That observation is for the basic-config probe. It is not a transcript of `users?action=get`.

**Documented limitations**

- The guide is general. A product may not support every feature (`docs/matrix-integration.md`, “Supported device families” and “Documented support ≠ hardware-verified support”).
- No local document shows the get response field list, an example body, or a code that means “this `user-id` is absent.”
- `adapter/mod.rs` `device_user_already_gone` comments that guide code 10 is “no record found” and code 13 is “user id not found.” Those two codes are not in `client/response_codes.rs`, and no document under `docs/` quotes that table row. The worker does not send `delete`, and it does not treat 10 or 13 as “user absent” on a get. Absence is **not** confirmed by current evidence.
- `getusercount` (`docs/matrix-integration.md`, Commands table) is a total user count. It cannot confirm one user.

### 2. Credential get — not a PIN or user-identity verifier

`docs/matrix-integration.md`, Credentials row: `/device.cgi/credential` supports `set`, `get`, and `delete`. Types include finger, card, palm, and face. Data may be in the body. Retrieving a captured credential uses credential get, not the `enrolluser` response (“Enrollment vs credential HTTP”).

The client methods that exist are narrower than that sentence:

| Method | Request | What the code keeps |
|---|---|---|
| `get_credential` | `GET /device.cgi/credential?action=get&type=2&user-id=&format=xml` | Card fields. The comment says type 2 is the documented card credential and that omitting `type` produced “Request Incomplete Command” on one firmware. Callers must not log the body. |
| `get_face_image` | `GET /device.cgi/credential?action=get&type=6&user-id=` | JPEG or PNG only. Type 5, the matching template, is never requested. |

ADR-012: the guide mentions `card1` and `card2` on both `/users` and `/credential` (`type=2`) and gives no worked card `set` example. `set_card` stays unimplemented.

Neither request is documented as returning `user-pin`, `user-active`, `name`, or `ref-user-id`. A card or face body cannot confirm `set_user` or `set_pin`.

### 3. Per-user counts — `GET /device.cgi/command?action=getcount`

`docs/matrix-integration.md`, Commands table: `getcount` is enrolled template/credential counts for one user. `user-id` is mandatory. It is not a user inventory.

The client sends `action=getcount`, `user-id`, and `format=text`. `enrollment.rs` `credential_counts` reads `card-count`, `face-count`, and `finger-count`. The comment says the guide encodes a present value as count-minus-one (`0` means one) and that a missing field means that credential is not on the user. There is no `pin-count` in that parser or in the local guide summary.

`adapter/mod.rs` `credential_counts` may call `get_user` only to read `user-index` and retry `getcount` with that index. That path is for enrollment capture. The sync worker does not use it. A count of cards, faces, or fingers does not say whether the PIN from `set_pin` is the PIN stored in this application.

## Outcome classes

These classes are for one worker attempt of `set_user` or `set_pin`.

| Class | When it is established today | What the worker does |
|---|---|---|
| Confirmed operation applied | The adapter returns success: HTTP 2xx and `Response-Code=0` on that `users?action=set`. | `set_user`: `mark_provisioned`, then `record_success` with the claim generation. `set_pin`: `record_success` only. No following get. |
| Confirmed operation absent | Not established. No quoted get response means “this user or this PIN is not on the device.” Codes 10 and 13 are a code comment, not a catalogued get result, and the worker does not send them. | The worker does not take an “absent” branch. |
| Device unreachable or outcome unknown | `Timeout`, `Unreachable`, or `BadResponse` from the adapter. A lost response can mean the device applied the set, rejected it, or never saw it. `retry.rs` states that a timeout is not proof the device rejected the write. | Retry while `attempt_count` is below `DEFAULT_SYNC_MAX_ATTEMPTS` (5). Backoff starts at 15 seconds and doubles to a 600 second cap. After the cap, `record_failure` with `MATRIX_TIMEOUT`, `MATRIX_UNREACHABLE`, or `MATRIX_BAD_RESPONSE`. `provisioned_at` stays unset. |
| Operation unsupported or response ambiguous | `AuthFailed`, `InvalidTarget`, `InvalidArgument`, and any `ApiError` on the first attempt. Also a get body whose only success signal is the substring `user-index`, a credential type-2 or type-6 body, and a `getcount` body. None of those identify the PIN or prove the fields of the set that just timed out. | Auth and `ApiError` fail immediately (`MATRIX_AUTH_FAILED`, `MATRIX_API_ERROR`, and the other permanent codes in `effect_of_matrix`). Ambiguous reads are not consulted. |

`BadResponse` is retried because the worker groups it with transport loss. A body that is not a parseable `Response-Code` is still an unknown Matrix outcome, not a confirmed rejection and not a confirmed apply.

Operational waits (`DEVICE_INACTIVE`, missing password, database unavailable, PIN enrollment not yet provisioned) retry without consuming the five-attempt cap. They are local decisions made before HTTP. They are not device outcomes.

## Can a read resolve a timeout without exposing a PIN?

No. The documents do not establish a read that answers either write, and they do not establish a PIN check that avoids the secret.

**`set_user`.** The only candidate is `users?action=get` for the same `user-id`. Using it to decide “the set applied” would require a transcript that shows the returned `user-id`, `ref-user-id`, `name`, and `user-active`, and a rule for a missing `Response-Code`. Phase 0.1 (`docs/engineering/matrix-readback-lab.md`) recorded the blocker and did not produce that transcript. The client’s `user-index` shortcut would mark a user present without comparing those fields. If the body also contains `user-pin` or a card number, the worker must not log it, store it, or return it to a command. Until a redacted transcript shows which keys exist, a get after a timeout cannot move the job to confirmed.

**`set_pin`.** Success in the adapter is only `Response-Code=0` on the set. No local guide quotation describes a get that reports “PIN configured” without the digits. `credential?action=get&type=2` is card data. `type=6` is a face image. `getcount` parses card, face, and finger counts. Comparing a decrypted PIN with a `user-pin` value in a get body is not documented, and it would put the PIN in a response the process must not log. Roadmap 0.3 (enter on the door, or a credential get, after `set_pin`) is also not done. A timed-out `set_pin` stays outcome unknown.

Retrying the same `users?action=set` fields is the worker’s current response to that unknown. It relies on the update reading in `docs/synchronization.md`. It does not convert the lost attempt into a confirmed apply.

## Where a later reconciliation would sit

The worker is the only executor of queued `set_user` and `set_pin`.

1. `claim_due_per_device` claims one due job per device and increments `attempt_count` and `claim_generation` (`sync_jobs.rs`).
2. `prepare` reads Postgres and decrypts secrets. It returns before HTTP.
3. `perform` calls `MatrixAdapter::set_user` or `set_pin`, then drops the device password.
4. `apply_http` calls `record_success`, `record_retry`, or `record_failure` with that same `claim_generation`.

`record_success`, `record_retry`, and `record_failure` update a row only when `status = 'claimed'` and `claim_generation` equals the generation returned by the claim. A stale generation updates nothing.

`recover_expired_claims` returns a claim older than the lease to `pending` and increments `claim_generation`. The recommended lease is 120 seconds (`lease.rs` `RECOMMENDED_SYNC_LEASE`). The repository does not read that constant; the worker passes `expired_before`.

`retry_sync_job` (`retry.rs` `requeue_failed`) does not call Matrix. It requires `status = 'failed'` and the expected generation, then sets `pending`, `attempt_count = 0`, and `claim_generation + 1`. Planning does not reset a failed row by itself.

A read that tries to resolve a timeout belongs inside step 4, on the claimed generation, after `Timeout`, `Unreachable`, or `BadResponse`, and before `record_retry` or `record_failure`:

- The read goes through the existing Matrix client, not through a Tauri command and not through `retry_sync_job`.
- `record_success` uses the generation still held by this claim. If recovery has already bumped the generation, the completion returns `None` and this attempt must not set `provisioned_at`.
- Another worker must not be started to do the read. One claimed chain per device stays in place.
- If the read itself times out or returns an ambiguous body, the job stays on the existing retry path. The read does not become a second success rule.
- The device password and the PIN stay in the worker for that call and are dropped afterward. The get body is not logged and is not written to `last_error_code`.

That hook is not implemented. Adding it before the transcript would choose a success predicate the guide quotations do not supply.

`hardware.rs` still calls `set_user` during reader enrollment, and `removal.rs` still calls `delete_user` directly. Those paths are outside this queue. A worker-only read would not cover them.

## Unresolved questions

1. After `users?action=set`, does `users?action=get&user-id=` on this door model return `Response-Code`, `user-id`, `ref-user-id`, `name`, `user-active`, and `user-index`?
2. Does that body include `user-pin`, `card1`, or `card2`? If a key is present, the value is a secret and must be redacted in the note.
3. What body and `Response-Code` come back for a `user-id` that was never set? Does the device use code 10 or 13, or something else? This needs an unused id, not a delete.
4. Does a PIN-only `users?action=set` leave `name`, `user-active`, and `ref-user-id` unchanged? The local documents do not say.
5. Is there any documented non-secret field that means “the PIN matches the value we sent”? None was found in the local quotations.
6. The original guide PDF is not in the searched trees. A later reading of the users-get parameter table may answer 1–5 without a device. It has not been available for this note.
7. Which door and which unused ids are approved for the transcript. The lab note stopped because the local `devices` table was empty and no id was named.

## Recommendation

Do not add read-back to the worker in the next slice. The smallest next slice is still the Phase 0.1 door transcript, not Rust. `docs/engineering/matrix-readback-lab.md` records why that transcript is missing. It is not a substitute for it.

On one authorized door, using the existing client:

1. `users?action=set` for one lab `user-id`, then `users?action=get` for that same id.
2. Save the get body with secrets redacted. Quote `Response-Code` if present, and list the field names. Record whether `user-pin` or a card number key appears; do not record the values.
3. `users?action=get` for one unused `user-id`. Record only the `Response-Code` and whether `user-index` appears. Do not delete a user to manufacture that case.
4. Do not call `users?action=delete`, do not send `user-pin=` to clear a PIN, and do not call `credential?action=set`.

Acceptance of that note matches roadmap 0.1: either the get fields are safe to compare from the worker, or the note says which field must not be trusted. `set_pin` stays unresolved by read-back unless that note shows a non-secret indicator, which the current documents do not describe.

Until that transcript exists, a timeout remains outcome unknown, and the worker’s rewrite-and-retry policy stays the only documented handling. The transcript still needs an authorized door and an approved unused `user-id` before any hardware call.
