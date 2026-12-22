# Service API v2

Start `iot-power-tui --service [--addr 127.0.0.1:8080] [--data-dir DIR]`.
The default listener is loopback. An explicit non-loopback bind enables anonymous
reads and requires `Authorization: Bearer TOKEN` for every write (PUT, POST, DELETE).
Set `IOT_POWER_TOKEN` in both server and client environments. Missing server tokens
disable writes on non-loopback listeners. Unauthorized writes return 401. Loopback
listeners allow writes without a token. Use only trusted networks. HTTP has no TLS.
API v1 and legacy databases are unsupported.
All values use V, A, W and Wh; chart bucket times are UTC epoch 100 ms units.

## Live status

`GET /api/v2/status` returns a cached JSON object, refreshed approximately 10 Hz.
Clients poll approximately 5 Hz. No database history scans or raw frames occur in this endpoint.

| Field | Meaning |
| --- | --- |
| `version` | API version, currently `2` |
| `instance` | Unique identity for this service process |
| `session_id` | Current session's UUIDv7, or null before initialization |
| `state` | `Connecting`, `Calibrating`, `Capturing`, `Stopped`, `Fault` |
| `device` | Device identifier or null |
| `received`, `accepted` | Input sample counters in the current session |
| `records`, `saved`, `saved_source` | Generated logical records, committed logical records, and inputs represented by those records |
| `buffered_bytes`, `writing_bytes` | Total pending bytes and the sealed/writing subset |
| `committed_bytes` | Estimated memory size of committed batches, independent of database file size |
| `duration_secs` | Elapsed capture time in seconds |
| `config` | Current session recording settings (`buffer_size_bytes`, `sample_rate_hz`) |
| `gaps`, `invalid`, `dropped` | Missing packets, invalid samples, dropped samples |
| `error` | Capture fault description or null |
| `rate` | Recent received samples/second |
| `updated_at` | Snapshot generation UTC RFC 3339 time |
| `latest` | Null or timestamp, voltage_v, current_a, power_w, energy_wh |
| `count`, `averages`, `peak_power` | Display sample count, means in voltage/current/power order, peak W |
| `buckets` | At most 600 aggregate buckets, covering at most 60 seconds |

Each bucket contains `time`, `segment`, and `values` in voltage/current/power order.
Each value contains `count`, `mean`, `min`, `max`. Merge with sample-count weights;
preserve min/max, and never join different segments. Server aggregation already breaks
packet/time gaps and resets on backwards measurement time. Replace the full client
history on each response; process/session identity changes must not join old curves.
A successful HTTP response does not mean the device is capturing: inspect `state`.

## Sessions

`GET /api/v2/sessions[?before=ID]` returns up to 50 sessions in descending ID order.
For the next page, use the last returned ID as `before`; an empty array is the end.
Each entry has `id` (UUIDv7 string), `name`, `device`, `started_at`, `ended_at`, `saved`, and `outcome`.
Active session `ended_at` is null, and counters reflect committed batches; full
received/accepted/error accounting is finalized when capture ends. An unclean
process exit also leaves null `ended_at` and `incomplete`; this is not proof that
the session is still capturing. Compare its ID to live status.

### History and management

* `GET /api/v2/sessions/{id}/history?from=...&to=...&points=600` accepts optional
  RFC3339 times and 1–2000 chart points. The response includes the UUID `session_id`
  and `data` with time bounds, points, extrema, discontinuities and statistics.
* `GET /api/v2/sessions/{id}/measurements?before=ID` returns up to 100 logical
  records. The cursor is a numeric record ID local to that file.
* `POST /api/v2/sessions/{id}/rotate` accepts an action (`save` or `discard`) and
  a session name, and returns `old_session_id` and `new_session_id`.
* `DELETE /api/v2/sessions/{id}` deletes a finished session. Success returns 204.
  The current capture is protected.

## Download

`GET /api/v2/sessions/{id}/download` streams `application/vnd.sqlite3`.
For an active session, the server inserts a FIFO input barrier, closes the current
partial aggregation interval and flushes all preceding records. The writer pins a
read-only WAL transaction before processing later data. Capture continues; post-barrier
records are excluded. Draining/faulted sessions with unsaved data return an error
instead of exporting stale disk contents.

Finished sessions stream directly from their standalone database. Active
sessions use a stepped SQLite backup of the pinned read transaction. The
temporary result uses schema version 3 and includes `export_metadata` with the
source UUID, export time and `partial=1`. The snapshot remains incomplete.
Temporary files are released when the stream ends or is dropped.

Only one export/stream is allowed at once. Concurrent downloads return 409.
The client writes a unique `.part`, validates the file, and publishes a new
`.db` without replacing existing downloads.

## Lifecycle and resource limits

The HTTP listener binds before capture starts. USB reconnect backoff is
2/4/8/16/30 seconds; successful samples reset it. Each reconnect starts a new
calibrated session. Storage faults stop capture and retain uncommitted memory.
After repair, reapply configuration to retry the drain before a new session.
Replay EOF leaves the API available. SIGINT/SIGTERM cancels capture, drains the
accepted queue, finalizes the session and closes connections. If the final flush
fails, the process retains buffers and retries every two seconds; repair storage
and allow it to finish. Forcing termination loses those memory buffers. Large snapshots
can retain WAL pages until export finishes; allow sufficient server disk space.
The database is never automatically pruned.

## Runtime configuration

`GET /api/v2/config` returns:

```json
{"buffer_size_bytes":10000000,"sample_rate_hz":10000,"revision":0,"state":"idle","pending":null,"error":null}
```

`PUT /api/v2/config` accepts all three fields:

```json
{"buffer_size_bytes":10000000,"sample_rate_hz":333,"revision":0}
```

Bytes must be 64000–256000000; rate must be an integer 1–10000. Invalid
configuration returns **400** (malformed JSON/types may return **422**).
A stale revision or another application in progress returns **409**. An identical
idle configuration returns **200** without restarting capture. Changes return
**202** with `state="applying"` and `pending` settings; poll GET for completion.
The service drains/ends the old session in the background before starting the new
one. Live status remains available. On success `revision` increments, `state`
becomes `idle`, and `pending` clears. Failure leaves `state="failed"`, an error,
the old configuration/revision and retained buffers; repair storage and PUT again
with the current revision to retry. No new capture starts after a failed drain.
Settings are process-local and are not persisted as the next launch defaults.

The hardware remains at 10 kHz; this config only changes software recording.


## Compact live representation

New Clients request `GET /api/v2/status` with
`Accept: application/vnd.iot-power.live-v2`. This avoids serializing thousands of
chart floats to decimal on ARMv6. Without that exact Accept header, JSON remains
available for API v2 consumers.

The binary response starts with eight ASCII bytes `IPLIVE02`, followed by a
little-endian u32 JSON-header length and u16 bucket count. The header is the usual
Live JSON object with an empty `buckets` array (maximum 16384 bytes). Each of at most
600 buckets then occupies 112 bytes: i64 `time`, u64 `segment`, then voltage/current/
power statistics, each u64 `count` followed by f64 `mean`, `min`, `max`. All words
are little-endian and floats retain their IEEE-754 bits. Exact payload length,
finite statistics and bounds are checked before allocation/rendering.
