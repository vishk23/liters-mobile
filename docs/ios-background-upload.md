# Host-executed uploads (iOS background `URLSession`)

Status: implemented in `Writer::prepare_push` / `complete_upload` / `abandon_upload`
(`crates/liters/src/writer.rs`) and exposed over UniFFI as `LitersWriter.preparePush()` /
`completePush(...)` / `abandonPush()`. Covered by `crates/liters/tests/host_upload.rs` and
`crates/liters-ffi/tests/host_upload_ffi.rs`. Not yet exercised on a device.

## Problem

Every liters operation is synchronous. `push()` streams each LTX file through the host
`HttpClient` while it holds the writer lock, so the transfer lives and dies with the calling
thread. On iOS that means an upload runs only while the app is in the foreground or inside a
short background-execution window. An incremental push (a few hundred KB) fits in that window. A
full snapshot does not: after a schema rewrite or `VACUUM` the next push is a full-database LTX of
hundreds of MB to over a GB, and it never finishes within a push-woken window.

iOS has one mechanism for transfers that outlive the app: a background `URLSession`. It has two
constraints that the synchronous API cannot meet:

1. it uploads **from a file** (`uploadTask(with:fromFile:)`), not from a stream the app feeds;
2. it reports completion through delegate callbacks, possibly to a **relaunched process** minutes
   or hours later.

## Design

A push is split at the network boundary.

```
prepare_push()                       host                           complete_upload(resp)
  capture WAL -> local L0  ──►  PUT url, headers, body = file  ──►  validate ack, advance
  checkpoint                     (background URLSession, may       verified-pos (persisted),
  lineage check (1 listing)       outlive the process)              prune uploaded L0
  describe next missing L0
```

`prepare_push` runs everything `push()` runs before the upload: the WAL→L0 capture (including a
snapshot when `verify()` requires one), threshold checkpointing, and the session lineage check.
It then returns the next L0 file the bucket is missing and the request to send it with:
`PUT {base}/ltx/0/{min:016x}-{max:016x}.ltx`, with the same `authorization` and fencing headers
the in-process client would send. The request description comes from the storage client
(`ReplicaClient::host_write_request`), so URL grammar stays in `liters-storage`.

The body is the writer's own L0 file in the meta directory. It is already durable (fsync + rename)
and immutable, so the host passes the path straight to `uploadTask(with:fromFile:)`. No copy is
made, and the phone needs no disk beyond what `push()` already uses.

`complete_upload` takes the response the host received (status, headers, body) and validates it
exactly as `write_ltx_file` validates its own (`ReplicaClient::finish_host_write`): the protocol
header must be present, the status maps to the same error taxonomy (401 `Unauthorized`, 409
`Conflict`, and so on), and the listing-line body must name the requested file with the local
file's size. On success the verified position advances and is persisted, and the L0 becomes
prunable. Files go up one at a time in TXID order, because the server accepts only the L0 that
extends its log. The host loops prepare, upload, complete while `upload` is non-nil.

`abandon_upload` forgets the cursor. The next prepare or push re-derives it from the bucket,
because whether the abandoned transfer landed is unknown.

## Crash safety

Nothing advances until `complete_upload` accepts a server acknowledgement. The cases:

| what happened | what the next call does |
|---|---|
| prepared, never sent (process died) | `prepare_push` describes the same file and request again |
| sent, completion delivered to a new process | `complete_upload` on a fresh `Writer` succeeds; the verified position is on disk |
| sent and landed, completion lost | the next lineage check recognises the bucket head as ours (below) |
| completion delivered twice | the second returns `already_complete`, no state change |
| `push()` uploaded the file first | the late completion returns `already_complete`; the server accepted the late PUT as an idempotent byte-identical re-push |
| completion after `reset_local` or a rebaseline | refused as stale, no state change; prepare again |

**Lost-acknowledgement recognition.** This change also applies to the synchronous path. The
lineage check used to treat any bucket max other than the verified position as foreign. A PUT that
landed but whose 200 never reached the writer (the app was killed) therefore cost a rebaseline and
a fresh full-database snapshot. That outcome is an inconvenience for a 300 KB delta and a disaster
for a 1 GB snapshot. Now, when the bucket is ahead of the verified position, by at most 64 files
that all exist locally, each such bucket file is compared with the local one: same single-TXID key
and size, same 100-byte header, and same 16-byte trailer. The header carries the capture's
millisecond timestamp and WAL offset and salts. The trailer carries the CRC-64 of the whole file.
If they match, the files are ours and the verified position catches up, at the cost of two small
ranged GETs per file. Any mismatch keeps the old behaviour (rebaseline). A test plants a valid
foreign file at the next TXID with the same pages and size but another capture's header, and the
check rebaselines on it.

**Server-side idempotency.** It was checked against the existing protocol and needed no change.
The writable mount accepts an L0 PUT only as an append (`min == cur + 1`) or as an exact
byte-identical re-push of an existing key (`docs/http-protocol.md`, Fencing). The receiver applies
by position, so a re-push never re-applies.

## Constraints for the host

- One prepared upload at a time, in order. Do not enqueue the next file before the previous one
  completes.
- Do not move, copy or delete `file_path`. liters prunes it once the bucket holds it.
- iOS file protection: the meta directory sits next to the database. If the database uses
  `NSFileProtectionComplete`, background uploads fail while the device is locked. Use
  `completeUntilFirstUserAuthentication` for the database directory (the GRDB default in most
  apps).
- `prepare_push` performs the capture and therefore the snapshot encode, which is CPU and disk
  work proportional to the database. Run the prepare that follows a schema rewrite in the
  foreground or in a `BGProcessingTask`. The upload is what survives suspension.
- `prepare_push` needs one listing GET through the writer's own (foreground) `HttpClient` when the
  session has not checked its lineage yet, for example right after a relaunch. Background
  relaunches give enough execution time for that.

## Candidate for mrkurt/liters

The trait methods (`host_write_request`, `finish_host_write`), the prepare/complete split and the
lost-ack recognition do not depend on NOOP. They are written as upstreamable changes.
