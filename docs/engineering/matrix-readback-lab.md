# Phase 0.1 lab note — `users?action=set` then `users?action=get`

**Status:** Blocked before hardware. Experiments A, B, and C were not performed. No production code was changed.

**Date:** 2026-12-06

This note separates what was read from the repository from what a door would have to show. It does not treat a mock, a code comment, or the earlier investigation as a device transcript.

## Evidence inspected

| Source | What it establishes | What it does not establish |
|---|---|---|
| `docs/engineering/matrix-readback-investigation.md` | Local quotations of guide v28, the client get shape, and the worker timeout policy. No device was contacted for that note. | A live set/get body. |
| `docs/matrix-integration.md`, Users row and “How the vendor API works” | `/device.cgi/users` is documented for `get`, `set`, and `delete`. Create requires `user-id` and `ref-user-id`. GET arguments sit in the query. Default body is text; `format=xml` asks for XML. Guide auth is HTTP Basic. | Get parameter table, example body, or a code that means the user is absent. The status banner on that file is stale about Digest and about sync. |
| `docs/engineering/api-design.md`, “Device API” | Same CGI shape. Default guide port 80. Do not invent request types. | A users-get sample. |
| `docs/architecture/decisions/ADR-011-matrix-client-foundation.md` | Success for an ordinary call is HTTP success and `Response-Code=0`. One ARGO FACE at `192.168.0.11` challenged Digest on `device-basic-config?action=get`. | A users set or users get on that unit. |
| `docs/architecture/decisions/ADR-012-matrix-adapter-set-user-pin.md` | `set_user` field names and `set_pin` field names. | That a following get echoes those fields. |
| `docs/matrix-argo-face-digest-reference.md` | Historical lab fixture: ARGO FACE, firmware V01R25.02, `192.168.0.11:80`, CGI root `/device.cgi/`. The address is an example, not a source constant. The recorded call is the basic-config probe. | Permission to create a user on that address now. No users-get transcript. |
| `src-tauri/src/matrix/adapter/mod.rs` `set_user` | Request field names the adapter would send. | A live response. |
| `src-tauri/src/matrix/client/mod.rs` `get_user` | The get the client would send, and the `user-index` acceptance shortcut. | That `user-index` means the preceding set applied. The guide sample named in the comment is not stored in the repo. |
| COSEC Devices API User Guide v28 PDF | Not in `Matrixcosec/`, `Downloads/`, or `Downloads/matrix-investigation/`. | Not inspected. No response field was inferred from it. |
| `Downloads/matrix-investigation/evidence/guide-hits/` | Product manuals only. No `device.cgi` users get. | A devices-API sample. |

The client get, checked again for this note, is:

```text
GET /device.cgi/users?action=get&user-id=<id>&format=text
```

`format=text` is what `get_user` sends. The guide summary allows text by default and XML when `format=xml` is present. This experiment did not send either form.

`get_user` returns success when HTTP is 2xx and `Response-Code=0`, and also when HTTP is 2xx and the body contains `user-index=` or `<user-index>` with no response code. That second rule is client behavior. It is not a device observation, and it is not proof that a write succeeded.

## Preconditions

| Check | Result |
|---|---|
| Authorized test device available for a user write | Not established. |
| API endpoint and authentication configured for that device | Not established. |
| Dedicated test `user-id` allocated and shown to be unused | Not established. The request names no id. |
| Operator approval to create or update that specific id | Not established. |
| The write cannot overwrite an existing user or a production door | Not established, because no id and no door were approved. |

Local application database `devices` has **0 rows**. The historical lab host `192.168.0.11` is not stored there. The `devices` table has credential columns; with no rows, no device password is configured in that database. No user id was selected from `device_users` or invented to fill the gap.

The address in the Digest reference stays a past probe example. It was not contacted. Choosing it, or any other host, and pairing it with an unapproved `user-id` would be an automatic choice of a possibly occupied id.

## Blocker

Hardware was not contacted. Experiments A, B, and C have no HTTP status, no `Response-Code`, and no response body.

To run them later, the operator needs to name all of the following in advance:

- the door host and port that may be written
- confirmation that the stored device account for that door may be used
- one `user-id` and one `ref-user-id` that are unused on that door and approved for a create
- one different `user-id` that is unused and approved only for a get

Until those are named, no id should be generated from the `VS######` sequence and sent to a door.

## Requests that were not sent

These are the field names the current adapter and client would use. They are examples of shape, not a transcript.

Experiment A, `set_user`, would be a GET with these names and no others:

```text
/device.cgi/users?action=set&user-id=<approved-id>&ref-user-id=<approved-ref>&name=<lab-name>&user-active=1
```

`enable-fr` is optional on the adapter and is omitted by the sync worker. `user-pin` is not part of `set_user`. No password, PIN, or `Authorization` value belongs in the note.

Experiment B would repeat the client get for that same `user-id`:

```text
/device.cgi/users?action=get&user-id=<approved-id>&format=text
```

Experiment C would use the same get with the second, unused id. It would not be preceded by a set, a delete, or a PIN change.

## Results

| Experiment | Performed | HTTP status | `Response-Code` | Body |
|---|---|---|---|---|
| A. Set the approved test user | No | — | — | — |
| B. Get that same user | No | — | — | — |
| C. Get an unused id | No | — | — | — |

There is no comparison between B and C. There is no observation of `user-index`, and no observation that a returned record matches a written `user-id`, `ref-user-id`, `name`, or `user-active`.

`user-index` alone would not be treated as proof of the write even if a later transcript contains it.

## What can be confirmed

From code and local documents only:

- The worker’s `set_user` is `GET /device.cgi/users?action=set` with `user-id`, `ref-user-id`, and optional `name` and `user-active`.
- The implemented read is `GET /device.cgi/users?action=get` with `user-id` and `format=text`.
- The application database currently has no device row from which this experiment could authenticate.
- This session did not create, delete, or modify a device user, and it did not send a PIN.

## What remains unknown

- Whether this door’s set response is HTTP 2xx with `Response-Code=0`, and which other non-secret fields that body contains.
- Whether the following get returns the written `user-id`, `ref-user-id`, `name`, and `user-active`.
- Whether that get body contains `user-pin` or card numbers. Those values must stay redacted if a later run sees the keys.
- Whether a get of an unused id differs from a get of the user just written, and which `Response-Code` it uses. Codes 10 and 13 remain a comment in `adapter/mod.rs`, not a result of this lab and not a catalog entry in `client/response_codes.rs`.
- Whether a missing `Response-Code` plus `user-index` is what this firmware returns. That is a client shortcut, not a measured body.

## Difference from the investigation report

`docs/engineering/matrix-readback-investigation.md` concluded that read-back cannot resolve a timeout and that Phase 0.1 still needed a door transcript. This note does not change that conclusion. It adds a precondition check: the local `devices` table is empty, no approved unused id was supplied, and the transcript was therefore not collected. No line of that report is replaced by a device observation.

## Still required from the guide or the vendor

The users-get parameter table and a response example from COSEC Devices API User Guide v28, including the code for an unknown `user-id`, and whether `user-pin` or card fields are present in a user get. The PDF was not available here. A vendor or guide answer would still need a redacted door transcript before the worker treated get as confirmation of set.

## Secret review

This file contains no password, PIN, token, `Authorization` header, or device-account username. The only address written here is the historical lab example already published in `docs/matrix-argo-face-digest-reference.md` and ADR-011. It was not used.

Production Rust, React, migrations, and tests were not modified for this note.
