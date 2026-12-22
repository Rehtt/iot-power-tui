//! One versioned SQLite file per capture. Native CC samples remain in raw frames.
mod codec;

use crate::{
    domain::Measurement,
    protocol::{self, UsbFrameInfo},
    recording::{Config, FrameRef, RecordedBatch},
    runtime::Shared,
    source::SessionInfo,
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

pub const FORMAT_VERSION: i64 = 3;

pub struct Store {
    conn: Connection,
    rate: u32,
    next_id: i64,
    energy_wh: f64,
    previous_end: Option<i64>,
    #[cfg(test)]
    sequence: u64,
}
impl Store {
    pub fn session_id(&self) -> i64 {
        1
    }
    #[cfg(test)]
    pub fn open(path: &str, info: &SessionInfo) -> Result<Self> {
        Self::open_config(path, info, Config::default())
    }
    pub fn open_config(path: &str, info: &SessionInfo, config: Config) -> Result<Self> {
        let mut conn = open_database(path)?;
        let tx = conn.transaction()?;
        ensure!(
            tx.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, u64>(0))? == 0,
            "session file already contains a capture; create a new session directory"
        );
        let timestamp_basis = if info.transport == "usb-cc" {
            "estimated: first packet reception, 100 us/sample, packet counter"
        } else {
            "source timestamp"
        };
        tx.execute(
            "INSERT INTO sessions(id,device_id,started_at,transport,calibration,
             calibration_received_at,timestamp_basis,outcome,name,sample_rate_hz,buffer_size_bytes)
             VALUES(1,?1,?2,?3,?4,?2,?5,'incomplete',?6,?7,?8)",
            params![
                info.device,
                info.received.to_rfc3339(),
                info.transport,
                info.calibration,
                timestamp_basis,
                info.name.clone().unwrap_or_default(),
                config.sample_rate_hz,
                config.buffer_size_bytes as u64,
            ],
        )?;
        tx.commit()?;
        Ok(Self {
            conn,
            rate: config.sample_rate_hz,
            next_id: 1,
            energy_wh: 0.0,
            previous_end: None,
            #[cfg(test)]
            sequence: 0,
        })
    }
    #[cfg(test)]
    pub fn insert_batches(&mut self, batches: &[crate::source::Batch]) -> Result<u64> {
        let mut sampler = crate::recording::Resampler::with_sequence(self.sequence);
        let recorded: Vec<_> = batches.iter().map(|b| sampler.process(b.clone())).collect();
        self.sequence += batches.len() as u64;
        self.insert_recorded(&recorded).map(|counts| counts.0)
    }
    pub fn insert_recorded(&mut self, batches: &[RecordedBatch]) -> Result<(u64, u64)> {
        let tx = self
            .conn
            .transaction()
            .context("begin capture transaction")?;
        let (mut next_id, mut energy, mut previous) =
            (self.next_id, self.energy_wh, self.previous_end);
        let (mut records, mut samples, mut gaps, mut invalid) = (0_u64, 0_u64, 0_u64, 0_u64);
        let (mut first_us, mut last_us) = (None::<i64>, None::<i64>);
        let mut max_chunk_span = 0_i64;
        let mut bounds = |start: i64, end: i64| {
            first_us = Some(first_us.map_or(start, |v| v.min(start)));
            last_us = Some(last_us.map_or(end, |v| v.max(end)));
        };
        for batch in batches {
            if let Some(frame) = &batch.frame {
                let native = self.rate == 10000 && frame.usb.is_some();
                let info = frame.usb.as_ref();
                let start = info.map(|value| value.first_timestamp.timestamp_micros());
                let end =
                    start.map(|value| value + (protocol::SAMPLES as i64 - 1) * protocol::SAMPLE_US);
                tx.prepare_cached(
                    "INSERT INTO frames(capture_sequence,packet_id,received_at,raw,missing_before,
                     invalid_samples,native,first_id,start_us,end_us,decode_version,sample_count,
                     energy_before_wh,energy_after_wh,mean_v,mean_a,mean_w,
                     min_v,min_a,min_w,max_v,max_a,max_w)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,
                            ?17,?18,?19,?20,?21,?22,?23)",
                )?
                .execute(params![
                    frame.sequence,
                    frame.packet_id,
                    frame.received.to_rfc3339(),
                    frame.raw,
                    frame.gaps,
                    frame.invalid,
                    native,
                    native.then_some(next_id),
                    start,
                    end,
                    info.map(|value| value.decode_version),
                    info.map(|value| value.sample_count),
                    info.map(|value| value.energy_before_wh),
                    info.map(|value| value.energy_after_wh),
                    info.map(|value| value.mean[0]),
                    info.map(|value| value.mean[1]),
                    info.map(|value| value.mean[2]),
                    info.map(|value| value.min[0]),
                    info.map(|value| value.min[1]),
                    info.map(|value| value.min[2]),
                    info.map(|value| value.max[0]),
                    info.map(|value| value.max[1]),
                    info.map(|value| value.max[2]),
                ])?;
                gaps += frame.gaps;
                invalid += frame.invalid;
                if native {
                    let info = info.unwrap();
                    ensure!(
                        batch.records.is_empty(),
                        "native CC frame must not duplicate decoded samples"
                    );
                    records += info.sample_count as u64;
                    samples += info.sample_count as u64;
                    next_id = next_id
                        .checked_add(info.sample_count as i64)
                        .context("measurement ID overflow")?;
                    energy = info.energy_after_wh;
                    if info.sample_count > 0 {
                        bounds(start.unwrap(), end.unwrap());
                        previous = end;
                    }
                    continue;
                }
            }
            for chunk in batch.records.chunks(256) {
                let mut encoded = Vec::with_capacity(chunk.len());
                for record in chunk {
                    let start = record.measurement.timestamp.timestamp_micros();
                    let end = record
                        .aggregate
                        .as_ref()
                        .map_or(start, |value| value.end.timestamp_micros());
                    let count = record.count();
                    ensure!(
                        count > 0 && count <= i64::MAX as u64,
                        "invalid source sample count"
                    );
                    let values = [
                        record.measurement.voltage_v,
                        record.measurement.current_a,
                        record.measurement.power_w,
                    ];
                    let gap_limit = if record.first.is_some() {
                        protocol::SAMPLE_US
                    } else {
                        100_000
                    };
                    let gap = previous.is_some_and(|value| {
                        start < value || start.saturating_sub(value) > gap_limit
                    });
                    let value = ReadRecord {
                        id: next_id,
                        start_us: start,
                        end_us: end,
                        measurement: record.measurement.clone(),
                        samples: count,
                        min: record.aggregate.as_ref().map_or(values, |a| a.min),
                        max: record.aggregate.as_ref().map_or(values, |a| a.max),
                        partial: record.aggregate.as_ref().is_some_and(|a| a.partial),
                        break_before: gap,
                        energy_before_wh: energy,
                        first: record.first,
                        last: record
                            .aggregate
                            .as_ref()
                            .and_then(|a| a.last)
                            .or(record.first),
                    };
                    ensure!(
                        values
                            .iter()
                            .chain(value.min.iter())
                            .chain(value.max.iter())
                            .chain([&value.measurement.energy_wh, &energy])
                            .all(|v| v.is_finite()),
                        "nonfinite recorded measurement"
                    );
                    energy = record.measurement.energy_wh;
                    next_id = next_id.checked_add(1).context("measurement ID overflow")?;
                    records += 1;
                    samples += count;
                    bounds(start, end);
                    previous = Some(end);
                    encoded.push(value);
                }
                let start = encoded.iter().map(|value| value.start_us).min().unwrap();
                let end = encoded.iter().map(|value| value.end_us).max().unwrap();
                max_chunk_span = max_chunk_span.max(end.checked_sub(start).unwrap_or(i64::MAX));
                let payload = codec::encode(&encoded)?;
                tx.prepare_cached(
                    "INSERT INTO chunks(first_id,record_count,start_us,end_us,payload)
                     VALUES(?1,?2,?3,?4,?5)",
                )?
                .execute(params![
                    encoded[0].id,
                    encoded.len() as u64,
                    start,
                    end,
                    payload
                ])?;
            }
        }
        tx.execute("UPDATE sessions SET saved_count=saved_count+?1,saved_source_count=saved_source_count+?2,accepted_count=accepted_count+?2,
            received_count=received_count+?2,missing_packets=missing_packets+?3,invalid_samples=invalid_samples+?4,
            first_us=CASE WHEN ?5 IS NULL THEN first_us WHEN first_us IS NULL THEN ?5 ELSE min(first_us,?5) END,
            last_us=CASE WHEN ?6 IS NULL THEN last_us WHEN last_us IS NULL THEN ?6 ELSE max(last_us,?6) END,
            max_chunk_span_us=max(max_chunk_span_us,?7)
            WHERE id=1",params![records,samples,gaps,invalid,first_us,last_us,max_chunk_span])?;
        tx.commit().context("commit captured frames and blocks")?;
        (self.next_id, self.energy_wh, self.previous_end) = (next_id, energy, previous);
        Ok((records, samples))
    }
    pub fn finish(&self, status: &Shared) -> Result<()> {
        let complete = status.error.is_none()
            && status.gaps == 0
            && status.invalid == 0
            && status.dropped == 0
            && status.accepted == status.saved_source;
        self.conn.execute(
            "UPDATE sessions SET ended_at=?1,outcome=?2,error=?3,
             received_count=?4,accepted_count=?5,saved_count=?6,missing_packets=?7,invalid_samples=?8,
             dropped_samples=?9,discarded_bytes=?10,saved_source_count=?11 WHERE id=1",
            params![
                chrono::Utc::now().to_rfc3339(),
                if complete { "complete" } else { "incomplete" },
                status.error,
                status.received,
                status.accepted,
                status.saved,
                status.gaps,
                status.invalid,
                status.dropped,
                status.discarded_bytes,
                status.saved_source,
            ],
        )?;
        Ok(())
    }
}

pub fn open_database(path: &str) -> Result<Connection> {
    if let Some(parent) = Path::new(path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).context("create session directory")?;
    }
    let mut conn = Connection::open(path).context("open session file")?;
    conn.busy_timeout(std::time::Duration::from_secs(2))?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let tables: u64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        version == FORMAT_VERSION || (version == 0 && tables == 0),
        "unsupported legacy database format; use a new data directory"
    );
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA cache_size=-2048; PRAGMA wal_autocheckpoint=0;")?;
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )?;
    let tx = conn.transaction()?;
    initialize_schema(&tx)?;
    tx.commit()?;
    Ok(conn)
}
// Publication and renaming must never create a missing file or run schema DDL.
fn open_existing(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(2))?;
    ensure!(
        conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))? == FORMAT_VERSION,
        "unsupported session format"
    );
    Ok(conn)
}
pub(crate) fn initialize_schema(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE IF NOT EXISTS sessions(
        id INTEGER PRIMARY KEY CHECK(id=1),device_id TEXT,started_at TEXT NOT NULL,ended_at TEXT,
        transport TEXT,calibration BLOB,calibration_received_at TEXT,timestamp_basis TEXT,
        outcome TEXT,error TEXT,received_count INTEGER NOT NULL DEFAULT 0,accepted_count INTEGER NOT NULL DEFAULT 0,
        saved_count INTEGER NOT NULL DEFAULT 0,missing_packets INTEGER NOT NULL DEFAULT 0,invalid_samples INTEGER NOT NULL DEFAULT 0,
        dropped_samples INTEGER NOT NULL DEFAULT 0,discarded_bytes INTEGER NOT NULL DEFAULT 0,
        sample_rate_hz INTEGER NOT NULL DEFAULT 10000,buffer_size_bytes INTEGER NOT NULL DEFAULT 10000000,
        saved_source_count INTEGER NOT NULL DEFAULT 0,name TEXT NOT NULL DEFAULT '',first_us INTEGER,last_us INTEGER,
        max_chunk_span_us INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS frames(id INTEGER PRIMARY KEY,capture_sequence INTEGER NOT NULL UNIQUE,
        packet_id INTEGER,received_at TEXT NOT NULL,raw BLOB NOT NULL,missing_before INTEGER NOT NULL,invalid_samples INTEGER NOT NULL,
        native INTEGER NOT NULL,first_id INTEGER,start_us INTEGER,end_us INTEGER,decode_version INTEGER,sample_count INTEGER,
        energy_before_wh REAL,energy_after_wh REAL,mean_v REAL,mean_a REAL,mean_w REAL,min_v REAL,min_a REAL,min_w REAL,max_v REAL,max_a REAL,max_w REAL);
        CREATE INDEX IF NOT EXISTS frames_time ON frames(start_us,end_us) WHERE native=1;
        CREATE INDEX IF NOT EXISTS frames_records ON frames(first_id) WHERE native=1;
        CREATE TABLE IF NOT EXISTS chunks(id INTEGER PRIMARY KEY,first_id INTEGER NOT NULL UNIQUE,record_count INTEGER NOT NULL,
        start_us INTEGER NOT NULL,end_us INTEGER NOT NULL,payload BLOB NOT NULL);
        CREATE INDEX IF NOT EXISTS chunks_time ON chunks(start_us,end_us);
        PRAGMA user_version=3;")?;
    Ok(())
}
pub(crate) fn read_connection(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(2))?;
    ensure!(
        conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == FORMAT_VERSION,
        "unsupported legacy database format; use a new data directory"
    );
    Ok(conn)
}
/// Seal a stopped or recovered capture into one self-contained SQLite file.
pub fn finalize_file(path: &Path) -> Result<()> {
    ensure!(path.is_file(), "session file is missing");
    let conn = open_existing(path)?;
    ensure!(
        conn.query_row("SELECT count(*) FROM sessions WHERE id=1", [], |row| row
            .get::<_, u64>(0))?
            == 1,
        "session file is empty"
    );
    conn.execute("UPDATE sessions SET ended_at=?1,outcome='incomplete',error=coalesce(error,'capture recovered after interruption')
            WHERE ended_at IS NULL", [chrono::Utc::now().to_rfc3339()])?;
    let (busy, log, done): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    ensure!(
        busy == 0 && (log == done || log == 0),
        "session snapshot is still in use; cannot finalize"
    );
    conn.close()
        .map_err(|(_, error)| error)
        .context("close finalized session")?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub device: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub saved: u64,
    pub outcome: Option<String>,
    pub name: String,
    pub frames: u64,
}
pub fn session_metadata(path: &Path) -> Result<SessionMetadata> {
    let conn = read_connection(path)?;
    conn.query_row(
        "SELECT device_id,started_at,ended_at,saved_count,outcome,name,
         (SELECT coalesce(max(id),0) FROM frames) FROM sessions WHERE id=1",
        [],
        |row| {
            Ok(SessionMetadata {
                device: row.get(0)?,
                started_at: row.get(1)?,
                ended_at: row.get(2)?,
                saved: row.get(3)?,
                outcome: row.get(4)?,
                name: row.get(5)?,
                frames: row.get(6)?,
            })
        },
    )
    .context("read session metadata")
}
#[derive(Clone, Serialize, Deserialize)]
pub struct MeasurementDetail {
    pub id: i64,
    pub ts: String,
    pub voltage_v: Option<f64>,
    pub current_a: Option<f64>,
    pub power_w: Option<f64>,
    pub energy_wh: Option<f64>,
    pub samples: u64,
    pub partial: bool,
}
#[derive(Clone, Debug)]
pub(crate) struct ReadRecord {
    pub id: i64,
    pub start_us: i64,
    pub end_us: i64,
    pub measurement: Measurement,
    pub samples: u64,
    pub min: [f64; 3],
    pub max: [f64; 3],
    pub partial: bool,
    pub break_before: bool,
    pub energy_before_wh: f64,
    pub first: Option<FrameRef>,
    pub last: Option<FrameRef>,
}
#[derive(Clone, Copy)]
pub(crate) struct HistoryRange {
    pub start: i64,
    pub end: i64,
    pub points: usize,
}
impl HistoryRange {
    fn bucket(self, time: i64) -> usize {
        (((time as i128 - self.start as i128) * self.points as i128
            / (self.end as i128 - self.start as i128 + 1).max(1)) as usize)
            .min(self.points - 1)
    }
}
fn frame_records(
    conn: &Connection,
    id: i64,
    summary: bool,
    device: &std::sync::Arc<str>,
    calibration: &[u8],
) -> Result<Vec<ReadRecord>> {
    let mut statement = conn.prepare_cached(
        "SELECT first_id,capture_sequence,missing_before,invalid_samples,decode_version,
                start_us,energy_before_wh,sample_count,mean_v,mean_a,mean_w,
                min_v,min_a,min_w,max_v,max_a,max_w,energy_after_wh
         FROM frames WHERE id=?1",
    )?;
    let (first_id, sequence, gaps, invalid, info) = statement.query_row([id], |row| {
        let start: i64 = row.get(5)?;
        let first_timestamp = chrono::DateTime::from_timestamp_micros(start)
            .ok_or(rusqlite::Error::IntegralValueOutOfRange(5, start))?;
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, u64>(1)?,
            row.get::<_, u64>(2)?,
            row.get::<_, u64>(3)?,
            UsbFrameInfo {
                decode_version: row.get(4)?,
                first_timestamp,
                energy_before_wh: row.get(6)?,
                sample_count: row.get(7)?,
                mean: [row.get(8)?, row.get(9)?, row.get(10)?],
                min: [row.get(11)?, row.get(12)?, row.get(13)?],
                max: [row.get(14)?, row.get(15)?, row.get(16)?],
                energy_after_wh: row.get(17)?,
            },
        ))
    })?;
    ensure!(
        info.decode_version == 1,
        "unsupported CC decoding version {}",
        info.decode_version
    );
    if summary && invalid == 0 {
        return Ok(vec![ReadRecord {
            id: first_id,
            start_us: info.first_timestamp.timestamp_micros(),
            end_us: info.first_timestamp.timestamp_micros()
                + (protocol::SAMPLES as i64 - 1) * protocol::SAMPLE_US,
            measurement: Measurement {
                timestamp: info.first_timestamp,
                device_id: device.clone(),
                voltage_v: info.mean[0],
                current_a: info.mean[1],
                power_w: info.mean[2],
                energy_wh: info.energy_after_wh,
                status: "estimated_timestamp".into(),
                raw: Vec::new(),
            },
            samples: info.sample_count as u64,
            min: info.min,
            max: info.max,
            partial: false,
            break_before: gaps > 0,
            energy_before_wh: info.energy_before_wh,
            first: Some(FrameRef { sequence, index: 0 }),
            last: Some(FrameRef {
                sequence,
                index: 799,
            }),
        }]);
    }
    let raw: Vec<u8> = conn.query_row("SELECT raw FROM frames WHERE id=?1", [id], |r| r.get(0))?;
    let calibration = protocol::Calibration::parse(calibration)?;
    let decoded = protocol::decode_frame(&calibration, device.clone(), &raw, &info)?;
    let mut before = info.energy_before_wh;
    let mut previous = None;
    Ok(decoded
        .into_iter()
        .enumerate()
        .map(|(offset, (index, measurement))| {
            let values = [
                measurement.voltage_v,
                measurement.current_a,
                measurement.power_w,
            ];
            let gap = previous.map_or(gaps > 0 || index > 0, |value| index != value + 1);
            previous = Some(index);
            let value = ReadRecord {
                id: first_id + offset as i64,
                start_us: measurement.timestamp.timestamp_micros(),
                end_us: measurement.timestamp.timestamp_micros(),
                energy_before_wh: before,
                measurement,
                samples: 1,
                min: values,
                max: values,
                partial: false,
                break_before: gap,
                first: Some(FrameRef { sequence, index }),
                last: Some(FrameRef { sequence, index }),
            };
            before = value.measurement.energy_wh;
            value
        })
        .collect())
}
/// Visit only intersecting units. Complete native frames in one chart bucket use their persisted summaries.
pub(crate) fn visit_history(
    conn: &Connection,
    range: HistoryRange,
    cancel: &AtomicBool,
    mut visit: impl FnMut(ReadRecord) -> Result<()>,
) -> Result<()> {
    let max_span: i64 = conn.query_row(
        "SELECT max_chunk_span_us FROM sessions WHERE id=1",
        [],
        |row| row.get(0),
    )?;
    let chunk_start = if max_span == i64::MAX {
        i64::MIN
    } else {
        range.start.saturating_sub(max_span)
    };
    let mut stmt = conn.prepare(
        "SELECT 0 AS kind,id,first_id,start_us,end_us
            FROM frames INDEXED BY frames_time
            WHERE native=1 AND sample_count>0 AND start_us>=?3 AND start_us<=?2 AND end_us>=?1
            UNION ALL SELECT 1,id,first_id,start_us,end_us
            FROM chunks INDEXED BY chunks_time
            WHERE start_us>=?4 AND start_us<=?2 AND end_us>=?1
            ORDER BY first_id",
    )?;
    let (device, calibration): (std::sync::Arc<str>, Vec<u8>) = conn.query_row(
        "SELECT device_id,calibration FROM sessions WHERE id=1",
        [],
        |row| Ok((row.get::<_, String>(0)?.into(), row.get(1)?)),
    )?;
    let mut rows = stmt.query(params![
        range.start,
        range.end,
        range
            .start
            .saturating_sub((protocol::SAMPLES as i64 - 1) * protocol::SAMPLE_US),
        chunk_start
    ])?;
    while let Some(row) = rows.next()? {
        ensure!(!cancel.load(Ordering::Relaxed), "history query cancelled");
        let kind: i64 = row.get(0)?;
        let id: i64 = row.get(1)?;
        let start: i64 = row.get(3)?;
        let end: i64 = row.get(4)?;
        let records = if kind == 0 {
            frame_records(
                conn,
                id,
                start >= range.start
                    && end <= range.end
                    && range.bucket(start) == range.bucket(end),
                &device,
                &calibration,
            )?
        } else {
            let payload: Vec<u8> =
                conn.query_row("SELECT payload FROM chunks WHERE id=?1", [id], |r| r.get(0))?;
            codec::decode(&payload)?
        };
        for record in records {
            ensure!(!cancel.load(Ordering::Relaxed), "history query cancelled");
            if record.start_us >= range.start && record.start_us <= range.end {
                visit(record)?;
            }
        }
    }
    Ok(())
}
pub fn read_measurements(path: &Path, before: i64, limit: usize) -> Result<Vec<MeasurementDetail>> {
    ensure!(
        (1..=2000).contains(&limit),
        "measurement limit must be 1..2000"
    );
    let conn = read_connection(path)?;
    conn.execute_batch("BEGIN")?;
    let mut stmt = conn.prepare(
        "SELECT 0 AS kind,id,first_id
            FROM frames
            WHERE native=1 AND sample_count>0 AND first_id<?1
            UNION ALL SELECT 1,id,first_id
            FROM chunks
            WHERE first_id<?1
            ORDER BY first_id DESC",
    )?;
    let (device, calibration): (std::sync::Arc<str>, Vec<u8>) = conn.query_row(
        "SELECT device_id,calibration FROM sessions WHERE id=1",
        [],
        |row| Ok((row.get::<_, String>(0)?.into(), row.get(1)?)),
    )?;
    let mut units = stmt.query([before])?;
    let mut result = Vec::with_capacity(limit);
    while let Some(unit) = units.next()? {
        let id: i64 = unit.get(1)?;
        let values = if unit.get::<_, i64>(0)? == 0 {
            frame_records(&conn, id, false, &device, &calibration)?
        } else {
            let payload: Vec<u8> =
                conn.query_row("SELECT payload FROM chunks WHERE id=?1", [id], |r| r.get(0))?;
            codec::decode(&payload)?
        };
        for value in values.into_iter().rev().filter(|value| value.id < before) {
            let m = value.measurement;
            result.push(MeasurementDetail {
                id: value.id,
                ts: m
                    .timestamp
                    .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
                voltage_v: Some(m.voltage_v),
                current_a: Some(m.current_a),
                power_w: Some(m.power_w),
                energy_wh: Some(m.energy_wh),
                samples: value.samples,
                partial: value.partial,
            });
            if result.len() == limit {
                return Ok(result);
            }
        }
    }
    Ok(result)
}
pub fn time_range_name(start: &str, end: &str) -> String {
    let display = |value: &str| {
        chrono::DateTime::parse_from_rfc3339(value)
            .map(|t| {
                t.with_timezone(&chrono::Utc)
                    .format("%Y-%m-%d %H:%M:%SZ")
                    .to_string()
            })
            .unwrap_or_else(|_| value.into())
    };
    format!("{} - {}", display(start), display(end))
}
pub fn validate_session_name(name: &str) -> Result<String> {
    ensure!(
        !name.chars().any(char::is_control),
        "name contains control characters"
    );
    let name = name.trim();
    ensure!(name.len() <= 128, "name exceeds 128 UTF-8 bytes");
    Ok(name.into())
}
pub fn update_session_name(path: &Path, id: i64, name: &str) -> Result<()> {
    ensure!(id == 1, "session not found");
    let mut conn = open_existing(path)?;
    let tx = conn.transaction()?;
    let mut name = validate_session_name(name)?;
    if name.is_empty() {
        let (start, end): (String, Option<String>) = tx.query_row(
            "SELECT started_at,ended_at FROM sessions WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        name = time_range_name(
            &start,
            &end.unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
        );
    }
    ensure!(
        tx.execute("UPDATE sessions SET name=?1 WHERE id=1", [name])? == 1,
        "session not found"
    );
    tx.commit()?;
    Ok(())
}
pub fn delete_session(path: &Path, id: i64) -> Result<()> {
    ensure!(id == 1, "session not found");
    ensure!(
        session_metadata(path)?.ended_at.is_some(),
        "active session cannot be deleted"
    );
    let parent = path.parent().context("session file has no directory")?;
    ensure!(
        parent
            .parent()
            .and_then(Path::file_name)
            .is_none_or(|name| name != "pending"),
        "pending capture files must be saved or discarded as a group"
    );
    std::fs::remove_file(path).context("delete session file")?;
    for suffix in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        match std::fs::remove_file(std::path::PathBuf::from(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    if parent
        .file_name()
        .and_then(|name| uuid::Uuid::parse_str(&name.to_string_lossy()).ok())
        .is_some()
    {
        match std::fs::remove_dir(parent) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
            Err(error) => return Err(error).context("remove empty session directory"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        protocol::{
            tests::{packet, status},
            Calibration, Decoder,
        },
        recording::Resampler,
    };
    pub(crate) fn info() -> SessionInfo {
        SessionInfo {
            device: "synthetic".into(),
            transport: "usb-cc",
            calibration: status(),
            received: chrono::DateTime::from_timestamp_micros(1_700_000_000_000_000).unwrap(),
            name: None,
        }
    }
    #[test]
    fn native_frames_reconstruct_exact_measurements_and_paginate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.db");
        let info = info();
        let mut store = Store::open(path.to_str().unwrap(), &info).unwrap();
        let mut decoder = Decoder::new(
            Calibration::parse(&info.calibration).unwrap(),
            info.device.clone(),
        );
        let mut expected = Vec::new();
        for id in [u32::MAX, 0, 2] {
            let batch = decoder.decode(packet(id), info.received).unwrap();
            expected.extend(batch.samples.iter().map(|(_, m)| m.clone()));
            assert_eq!(store.insert_batches(&[batch]).unwrap(), 800);
        }
        let c = read_connection(&path).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM frames", [], |r| r.get::<_, u64>(0))
                .unwrap(),
            3
        );
        assert_eq!(
            c.query_row("SELECT count(*) FROM chunks", [], |r| r.get::<_, u64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='measurements'",
                [],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
            0
        );
        let mut before = i64::MAX;
        let mut actual = Vec::new();
        loop {
            let page = read_measurements(&path, before, 73).unwrap();
            if page.is_empty() {
                break;
            }
            before = page.last().unwrap().id;
            actual.extend(page);
        }
        actual.reverse();
        assert_eq!(actual.len(), expected.len());
        for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(actual.id, index as i64 + 1);
            assert_eq!(
                actual.voltage_v.unwrap().to_bits(),
                expected.voltage_v.to_bits()
            );
            assert_eq!(
                actual.current_a.unwrap().to_bits(),
                expected.current_a.to_bits()
            );
            assert_eq!(
                actual.power_w.unwrap().to_bits(),
                expected.power_w.to_bits()
            );
            assert_eq!(
                actual.energy_wh.unwrap().to_bits(),
                expected.energy_wh.to_bits()
            );
            assert_eq!(
                chrono::DateTime::parse_from_rfc3339(&actual.ts)
                    .unwrap()
                    .timestamp_micros(),
                expected.timestamp.timestamp_micros()
            );
        }
    }
    #[test]
    fn failed_frame_transaction_rolls_back_and_retry_reuses_logical_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.db");
        let info = info();
        let mut store = Store::open(path.to_str().unwrap(), &info).unwrap();
        store.conn.execute_batch("CREATE TRIGGER fail_frame BEFORE INSERT ON frames WHEN NEW.capture_sequence=1 BEGIN SELECT RAISE(FAIL,'synthetic failure'); END;").unwrap();
        let mut decoder = Decoder::new(
            Calibration::parse(&info.calibration).unwrap(),
            info.device.clone(),
        );
        let mut sampler = Resampler::new(10000);
        let pending: Vec<_> = (0..2)
            .map(|id| sampler.process(decoder.decode(packet(id), info.received).unwrap()))
            .collect();
        assert!(store.insert_recorded(&pending).is_err());
        assert_eq!(store.next_id, 1);
        assert_eq!(session_metadata(&path).unwrap().saved, 0);
        store.conn.execute_batch("DROP TRIGGER fail_frame").unwrap();
        assert_eq!(store.insert_recorded(&pending).unwrap(), (1600, 1600));
        assert_eq!(read_measurements(&path, 2, 1).unwrap()[0].id, 1);
    }
    #[test]
    fn generic_column_blocks_preserve_strings_raw_ranges_and_energy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("generic.db");
        let mut info = info();
        info.transport = "jsonl";
        let mut store = Store::open(path.to_str().unwrap(), &info).unwrap();
        let mut batch = crate::recording::tests::batch(0, 600);
        batch.frame.clear();
        batch.usb = None;
        for (index, m) in &mut batch.samples {
            m.device_id = format!("device{}", *index % 3).into();
            m.status = format!("status{}", *index % 5).into();
            m.raw = index.to_le_bytes().to_vec();
        }
        store.insert_batches(&[batch.clone()]).unwrap();
        let conn = read_connection(&path).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM chunks", [], |r| r.get::<_, u64>(0))
                .unwrap(),
            3
        );
        let mut stmt = conn
            .prepare("SELECT payload FROM chunks ORDER BY first_id")
            .unwrap();
        let mut values = Vec::new();
        for payload in stmt.query_map([], |row| row.get::<_, Vec<u8>>(0)).unwrap() {
            let payload = payload.unwrap();
            let decoded = codec::decode(&payload).unwrap();
            assert!(codec::decode(&payload[..payload.len() - 1]).is_err());
            values.extend(decoded);
        }
        for (record, (_, expected)) in values.iter().zip(&batch.samples) {
            assert_eq!(&*record.measurement.device_id, &*expected.device_id);
            assert_eq!(&*record.measurement.status, &*expected.status);
            assert_eq!(record.measurement.raw, expected.raw);
            assert_eq!(
                record.measurement.energy_wh.to_bits(),
                expected.energy_wh.to_bits()
            );
        }
    }
    #[test]
    fn finalized_and_recovered_files_are_self_contained_and_empty_files_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.db");
        let info = info();
        let mut store = Store::open(path.to_str().unwrap(), &info).unwrap();
        let mut decoder = Decoder::new(
            Calibration::parse(&info.calibration).unwrap(),
            info.device.clone(),
        );
        store
            .insert_batches(&[decoder.decode(packet(0), info.received).unwrap()])
            .unwrap();
        assert!(delete_session(&path, 1).is_err());
        drop(store);
        finalize_file(&path).unwrap();
        let metadata = session_metadata(&path).unwrap();
        assert!(metadata.ended_at.is_some());
        assert_eq!(metadata.outcome.as_deref(), Some("incomplete"));
        let copy = dir.path().join("copy.db");
        std::fs::copy(&path, &copy).unwrap();
        assert_eq!(read_measurements(&copy, i64::MAX, 1).unwrap()[0].id, 800);
        let empty = dir.path().join("empty.db");
        drop(open_database(empty.to_str().unwrap()).unwrap());
        assert!(finalize_file(&empty).is_err());
        assert!(Store::open(path.to_str().unwrap(), &info).is_err());
        let legacy = dir.path().join("legacy.db");
        Connection::open(&legacy)
            .unwrap()
            .execute_batch("CREATE TABLE measurements(id INTEGER);")
            .unwrap();
        let before = std::fs::read(&legacy).unwrap();
        assert!(Store::open(legacy.to_str().unwrap(), &info).is_err());
        assert_eq!(before, std::fs::read(legacy).unwrap());
    }
    #[test]
    fn aggregate_blocks_preserve_all_raw_frames_and_source_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aggregate.db");
        let info = info();
        let mut store = Store::open_config(
            path.to_str().unwrap(),
            &info,
            Config {
                sample_rate_hz: 100,
                ..Config::default()
            },
        )
        .unwrap();
        let mut decoder = Decoder::new(
            Calibration::parse(&info.calibration).unwrap(),
            info.device.clone(),
        );
        let mut sampler = Resampler::new(100);
        let batch = sampler.process(decoder.decode(packet(0), info.received).unwrap());
        let (_, mut samples) = store.insert_recorded(&[batch]).unwrap();
        if let Some(record) = sampler.finish() {
            samples += store
                .insert_recorded(&[RecordedBatch {
                    records: vec![record],
                    ..Default::default()
                }])
                .unwrap()
                .1;
        }
        assert_eq!(samples, 800);
        let details = read_measurements(&path, i64::MAX, 100).unwrap();
        assert_eq!(details.len(), 8);
        assert_eq!(details.iter().map(|row| row.samples).sum::<u64>(), 800);
        assert_eq!(session_metadata(&path).unwrap().frames, 1);
    }
    #[test]
    #[ignore = "manual synthetic 3-million-sample capture and complete publish benchmark"]
    fn bench_native_capture_and_publish() {
        use std::time::{Duration, Instant};
        let packets: u32 = std::env::var("BENCH_PACKETS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(3750);
        let samples = packets as u64 * 800;
        let dir = tempfile::tempdir().unwrap();
        let mut workspace =
            crate::workspace::CaptureWorkspace::new(dir.path().to_str().unwrap()).unwrap();
        let info = info();
        let mut store = Store::open_config(
            workspace.database.to_str().unwrap(),
            &info,
            Config::default(),
        )
        .unwrap();
        let mut decoder = Decoder::new(
            Calibration::parse(&info.calibration).unwrap(),
            info.device.clone(),
        );
        let mut sampler = Resampler::new(10000);
        let mut pending = Vec::with_capacity(32);
        let started = Instant::now();
        let mut writing = Duration::ZERO;
        for id in 0..packets {
            pending.push(
                sampler.process_usb(
                    decoder
                        .decode_usb(
                            packet(id),
                            info.received + chrono::TimeDelta::milliseconds(id as i64 * 80),
                        )
                        .unwrap(),
                ),
            );
            if pending.len() == 32 {
                let start = Instant::now();
                store.insert_recorded(&pending).unwrap();
                writing += start.elapsed();
                pending.clear();
            }
        }
        if !pending.is_empty() {
            let start = Instant::now();
            store.insert_recorded(&pending).unwrap();
            writing += start.elapsed();
        }
        store
            .finish(&Shared {
                received: samples,
                accepted: samples,
                saved: samples,
                saved_source: samples,
                ..Shared::default()
            })
            .unwrap();
        drop(store);
        let capture = started.elapsed();
        let started = Instant::now();
        workspace.save(|_, _| {}).unwrap();
        let publish = started.elapsed();
        let files = crate::workspace::list_files(&dir.path().join("sessions")).unwrap();
        assert_eq!(files.len(), 1);
        let bytes = std::fs::metadata(&files[0]).unwrap().len();
        assert_eq!(session_metadata(&files[0]).unwrap().saved, samples);
        let c = read_connection(&files[0]).unwrap();
        assert_eq!(
            c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        let first = read_measurements(&files[0], 2, 1).unwrap();
        assert_eq!(first[0].id, 1);
        assert_eq!(
            read_measurements(&files[0], i64::MAX, 1).unwrap()[0].id,
            samples as i64
        );
        assert!(
            bytes <= samples * 8 + 65536,
            "native capture exceeded 8 bytes/sample including indexes"
        );
        println!("packets={packets} samples={samples} capture_s={:.6} write_s={:.6} publish_s={:.6} file_bytes={bytes} bytes_per_sample={:.4}",capture.as_secs_f64(),writing.as_secs_f64(),publish.as_secs_f64(),bytes as f64/samples as f64);
    }
}
