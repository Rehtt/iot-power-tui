# Recording and storage

## Pipeline and memory

CC input remains 10,000 samples/s. Acquisition decodes packets into an eight-message
bounded ingress queue. USB samples carry only the packet index, voltage,
current and cumulative energy. Device and status strings belong to the packet.
The full-rate path reuses one measurement while updating statistics.
A separate processor owns full-rate statistics, energy
observations and 100 ms chart buckets; it publishes immutable display snapshots
about every 100 ms. UI rendering and HTTP snapshots do not take database locks.
Display reset changes only these statistics/history, not recording or energy.

Recording uses two ownership-transferred buffers, each defaulting to 10,000,000
bytes. Accounting includes `RecordedBatch`, allocated record-vector capacity,
raw bytes, device/status strings (conservatively charged even when shared), USB frame capacity and boxed aggregate metadata.
The resampler's one current aggregate, bounded ingress, deque/allocator bookkeeping,
SQLite caches (2 MiB per capture writer) and display snapshots are additional memory; 20 MB is not an RSS cap.
One complete input block can exceed a threshold; the already accepted ingress tail
is retained on overflow. Built-in USB blocks contain at most 800 samples / 3212 raw
bytes; JSONL lines are bounded to 1 MiB. No unlimited spill queue is used.

Capacity transfers a buffer without cloning its data. Transactions consume at most
32 blocks. Counts advance after commit. Commits retain SQLite synchronous
durability and WAL. Automatic checkpoints are disabled on capture connections.
Keep the WAL beside an active file. Do not copy the main file by itself during capture.
Use the download endpoint to get a consistent snapshot.
Replay groups up to 800 records or approximately 1 MiB per ingress message. A
single large record can exceed that bound. A malformed line ends the replay
after the preceding valid records have been submitted.

There is **no timed measurement flush**. Session metadata may be written earlier.
Stop, normal exit, configuration application and active download explicitly drain
partial buffers. On a write failure the transaction rolls back and its records stay
in memory; previously committed blocks are removed, so retry cannot duplicate them.
A full second buffer stops capture with an explicit backlog error. Forced termination
or power loss can lose all uncommitted memory. Local save refuses to report success
until accepted input is represented on disk. Service shutdown retains failed buffers
and retries the final flush every two seconds until storage is repaired.

## Software recording rate

`sample_rate_hz` is an integer 1–10000, with 10000 as the default. Full-rate CC capture saves raw frames with summary statistics. The application reconstructs samples on demand. Lower rates assign timestamps
to session-relative intervals using `floor((timestamp_us-origin_us)*rate/1000000)`;
integer arithmetic supports 333 Hz without rounding drift across packets. Other
sources retain their timestamps and are never upsampled.

Completed CC intervals are not marked partial solely because capture stops exactly
at their end.

An aggregate stores the arithmetic mean of each input voltage, current and power,
plus independent min/max. Power is averaged directly, not multiplied from mean V/A.
Its energy is the last input's cumulative Wh, integrated by the original source at
full input rate. Gaps, invalid sample indices, backwards time, barriers and session
end close intervals; no synthetic samples fill gaps. Early closure sets `partial=1`.
A backwards clock resets the time origin. Native USB raw frames and calibration
remain intact regardless of recording rate.

## Schema version 3

Use a new data directory. Old file formats are rejected. No migration is attempted.
A capture group has a UUIDv7 directory and each segment a UUIDv7 SQLite file.
Every file has a single local session (row 1). Public session IDs are filename stems.

* `sessions` contains device information, calibration, sample rate, timestamp basis,
  counters, outcome, and minimum and maximum UTC microseconds.
* `frames` retains CC packets in acquisition order, independently of wrapping packet
  IDs. Native rows include a decoder version, an indexed microsecond range, starting
  record ID, valid count, energy before and after the frame, and V/A/W statistics.
  The original packet and calibration are the source of full-rate measurement details.
* `chunks` holds indexed time ranges and binary payloads of at most 256 records for
  aggregates and non-CC input. The versioned little-endian encoding stores a string
  dictionary, microsecond bounds, counts, floating-point values, extrema, flags,
  frame references and source bytes. A recording-rate change starts a new file.

`accepted_count` counts accepted samples. `saved_count` counts logical records,
including each valid full-rate sample. `saved_source_count` counts the inputs those
records represent. Physical SQLite row counts are different. A complete session
has no gaps, invalid samples, drops or faults, and all accepted input is represented.
History reads indexed integer time ranges. The longest committed chunk duration bounds how far before the requested range the query must look. Full frames within a chart bucket can use stored
statistics. Boundary frames use the same decoder as live capture. Net energy
retains its sign and uses the cumulative energy immediately before the range.

## Publication and recovery

Local capture writes inside `pending/<capture-id>/`. Reconfiguration closes a
segment and starts another in the same directory. Save checks and checkpoints all
segments and publishes the whole group by renaming it into `sessions/` on the
same filesystem. No rows are imported. Discard only removes the pending group.
An open file lock prevents other processes from resolving a live capture.

Run `--pending` to list idle captures. Use `--recover UUID` to publish the
committed data or `--discard-pending UUID` to remove it. Recovered unfinished
sessions remain incomplete. No command can restore uncommitted memory.
The service writes directly to `sessions/`. See [API v2](service-api.md) for downloads.


## Synthetic performance check

Linux x86-64, release build, 3,750 synthetic CC packets (3,000,000 valid samples),
32 packets per transaction. Each time below is the median of five local runs.
The baseline used commit `18e7df8` and its `bench_staging_capture_and_import` test.
The replacement test exercises the packet-based decoder and directory publication.

| Measurement | Previous | Format 3 |
| --- | ---: | ---: |
| Decode, resample, write and finish | 4.362 s | 0.122 s |
| Time in insert_recorded | 4.036 s | 0.060 s |
| Save after capture | 8.781 s | 0.037 s |
| Final database size | 369,434,624 bytes | 15,626,240 bytes |
| Bytes per valid sample | 123.1 | 5.21 |

Reproduce with `cargo test --release --lib bench_native_capture_and_publish -- --ignored --nocapture`.
The test checks SQLite integrity, saved counts, and first and last record IDs.
These measurements exclude USB input delays, worker queues, rendering, the final
in-memory flush and active export. They do not predict end-to-end shutdown latency
or performance on an SD card. The historical [Zero W results](zero-w-validation.md)
cover earlier builds.
