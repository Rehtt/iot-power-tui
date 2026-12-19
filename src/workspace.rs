use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use std::path::{Path, PathBuf};

/// Deliberately has no automatic deletion: crashes/errors preserve staged data.
pub struct CaptureWorkspace {
    pub target: PathBuf,
    pub directory: PathBuf,
    pub database: PathBuf,
    committed: bool,
}
impl CaptureWorkspace {
    pub fn suggested_name(&self) -> Result<String> {
        let conn = crate::network::read_database(&self.database)?;
        let row: Option<(String, String)> = conn.query_row(
            "SELECT started_at,coalesce(ended_at,started_at) FROM sessions ORDER BY id DESC LIMIT 1",
            [], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        Ok(row
            .map(|(a, b)| format!("{a} - {b}"))
            .unwrap_or_else(|| "未命名会话".into()))
    }
    pub fn new(target: &str) -> Result<Self> {
        let target = std::path::absolute(target).context("resolve save destination")?;
        let parent = target.parent().unwrap_or(Path::new("."));
        let pending = parent.join(".iot-power-pending");
        std::fs::create_dir_all(&pending).context("create pending capture directory")?;
        let directory = tempfile::Builder::new()
            .prefix("capture-")
            .tempdir_in(pending)?
            .keep();
        let database = directory.join("capture.db");
        Ok(Self {
            target,
            directory,
            database,
            committed: false,
        })
    }
    pub fn save(&mut self, progress: impl Fn(u64, u64)) -> Result<Option<String>> {
        if !self.committed {
            anyhow::ensure!(self.database.exists(), "capture database is missing");
            crate::storage::import_capture(&self.database, &self.target, progress)?;
            // Set before cleanup. Retrying cleanup can never import the data twice.
            self.committed = true;
        }
        Ok(self.cleanup().err().map(|e| {
            format!(
                "数据已保存；缓存清理失败：{e:#}。位置：{}",
                self.directory.display()
            )
        }))
    }
    pub fn discard(&self) -> Result<()> {
        self.cleanup()
    }
    fn cleanup(&self) -> Result<()> {
        if self.directory.exists() {
            std::fs::remove_dir_all(&self.directory)
                .context("remove this run's capture directory")?;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        protocol::{
            tests::{packet, status},
            Calibration, Decoder,
        },
        runtime::Shared,
        source::SessionInfo,
        storage::Store,
    };
    fn populate(path: &Path, n: u32) {
        let info = SessionInfo {
            device: "synthetic".into(),
            transport: "usb-cc",
            calibration: status(),
            received: chrono::Utc::now(),
            name: None,
        };
        let mut store = Store::open(path.to_str().unwrap(), &info).unwrap();
        let mut decoder = Decoder::new(Calibration::parse(&status()).unwrap(), info.device.clone());
        for id in 0..n {
            assert_eq!(
                store
                    .insert_batches(&[decoder.decode(packet(id), chrono::Utc::now()).unwrap()])
                    .unwrap(),
                800
            );
        }
        store
            .finish(&Shared {
                accepted: n as u64 * 800,
                saved: n as u64 * 800,
                ..Shared::default()
            })
            .unwrap();
    }
    #[test]
    fn merges_multiple_sessions_remaps_frames_preserves_history_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("final.db");
        populate(&target, 1);
        let mut workspace = CaptureWorkspace::new(target.to_str().unwrap()).unwrap();
        populate(&workspace.database, 6);
        populate(&workspace.database, 2);
        let c = rusqlite::Connection::open(&target).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM measurements", [], |r| r
                .get::<_, u64>(0))
                .unwrap(),
            800
        );
        workspace.save(|_, _| {}).unwrap();
        workspace.save(|_, _| {}).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, u64>(0))
                .unwrap(),
            3
        );
        assert_eq!(
            c.query_row("SELECT count(*) FROM measurements", [], |r| r
                .get::<_, u64>(0))
                .unwrap(),
            7200
        );
        assert_eq!(c.query_row("SELECT count(*) FROM measurements m JOIN frames f ON f.id=m.frame_id WHERE m.session_id<>f.session_id",[],|r|r.get::<_,u64>(0)).unwrap(),0);
        assert_eq!(
            c.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
                .get::<_, u64>(
                0
            ))
            .unwrap(),
            0
        );
        assert!(!workspace.directory.exists());
    }
    #[test]
    fn failed_import_rolls_back_and_can_retry_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("final.db");
        populate(&target, 1);
        let c = rusqlite::Connection::open(&target).unwrap();
        c.execute_batch("CREATE TRIGGER fail_import BEFORE INSERT ON measurements WHEN (SELECT count(*) FROM measurements)>1000 BEGIN SELECT RAISE(FAIL,'synthetic import error'); END;").unwrap();
        let mut workspace = CaptureWorkspace::new(target.to_str().unwrap()).unwrap();
        populate(&workspace.database, 7);
        assert!(workspace.save(|_, _| {}).is_err());
        assert!(workspace.database.exists());
        assert!(!workspace.committed);
        assert_eq!(
            c.query_row("SELECT count(*) FROM measurements", [], |r| r
                .get::<_, u64>(0))
                .unwrap(),
            800
        );
        assert_eq!(
            c.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, u64>(0))
                .unwrap(),
            1
        );
        c.execute_batch("DROP TRIGGER fail_import").unwrap();
        workspace.save(|_, _| {}).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM measurements", [], |r| r
                .get::<_, u64>(0))
                .unwrap(),
            6400
        );
    }
    fn populate_staging(path: &Path, n: u32) {
        let info = SessionInfo {
            device: "synthetic".into(),
            transport: "usb-cc",
            calibration: status(),
            received: chrono::Utc::now(),
            name: None,
        };
        let mut store = Store::open_staging(
            path.to_str().unwrap(),
            &info,
            crate::recording::Config::default(),
        )
        .unwrap();
        let mut decoder = Decoder::new(Calibration::parse(&status()).unwrap(), info.device.clone());
        for id in 0..n {
            let batch = decoder.decode(packet(id), chrono::Utc::now()).unwrap();
            store.insert_batches(&[batch]).unwrap();
        }
        store
            .finish(&Shared {
                accepted: n as u64 * 800,
                saved: n as u64 * 800,
                saved_source: n as u64 * 800,
                ..Shared::default()
            })
            .unwrap();
    }
    fn wal_path(database: &Path) -> PathBuf {
        let mut name = database.as_os_str().to_owned();
        name.push("-wal");
        PathBuf::from(name)
    }
    #[test]
    fn staging_capture_stays_in_wal_and_imports_every_row() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("final.db");
        let mut workspace = CaptureWorkspace::new(target.to_str().unwrap()).unwrap();
        populate_staging(&workspace.database, 20);
        let id: i64 = crate::network::read_database(&workspace.database)
            .unwrap()
            .query_row("SELECT id FROM sessions", [], |r| r.get(0))
            .unwrap();
        crate::storage::update_staging_session_name(&workspace.database, id, "renamed").unwrap();
        assert!(!workspace.suggested_name().unwrap().is_empty());
        // Every writer is closed: nothing may have been checkpointed into capture.db.
        assert!(std::fs::metadata(&workspace.database).unwrap().len() < 64 * 1024);
        assert!(
            std::fs::metadata(wal_path(&workspace.database))
                .unwrap()
                .len()
                > 1024 * 1024
        );
        workspace.save(|_, _| {}).unwrap();
        let c = rusqlite::Connection::open(&target).unwrap();
        let counts: (u64, u64, u64) = c
            .query_row(
                "SELECT (SELECT count(*) FROM measurements),(SELECT count(*) FROM frames),(SELECT count(*) FROM sessions WHERE name='renamed')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(counts, (16000, 20, 1));
        assert_eq!(c.query_row("SELECT count(*) FROM measurements m JOIN frames f ON f.id=m.frame_id WHERE m.session_id<>f.session_id",[],|r|r.get::<_,u64>(0)).unwrap(),0);
        for index in [
            "measurements_session",
            "measurements_frame",
            "measurements_end_frame_nn",
        ] {
            let found: u64 = c
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    [index],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(found, 1, "saved database is missing {index}");
        }
        assert!(!workspace.directory.exists());
    }
    fn bench_packets() -> u32 {
        std::env::var("BENCH_PACKETS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3750)
    }
    /// Fills `workspace.database` like a live capture. Returns (total capture
    /// time, time spent in `insert_recorded`).
    fn capture_staging(
        workspace: &CaptureWorkspace,
        packets: u32,
    ) -> (std::time::Duration, std::time::Duration) {
        use std::time::{Duration, Instant};
        let samples = packets as u64 * 800;
        let info = SessionInfo {
            device: "synthetic".into(),
            transport: "usb-cc",
            calibration: status(),
            received: chrono::Utc::now(),
            name: None,
        };
        let mut store = Store::open_staging(
            workspace.database.to_str().unwrap(),
            &info,
            crate::recording::Config::default(),
        )
        .unwrap();
        let mut decoder = Decoder::new(Calibration::parse(&status()).unwrap(), info.device.clone());
        let mut sampler = crate::recording::Resampler::new(10000);
        let start = chrono::Utc::now();
        let mut pending = Vec::new();
        let mut writing = Duration::ZERO;
        let mut write = |store: &mut Store, pending: &mut Vec<_>| {
            let t = Instant::now();
            store.insert_recorded(pending).unwrap();
            writing += t.elapsed();
            pending.clear();
        };
        let capture = Instant::now();
        for id in 0..packets {
            let received = start + chrono::TimeDelta::milliseconds(80 * id as i64);
            let batch = decoder.decode(packet(id), received).unwrap();
            pending.push(sampler.process(batch));
            if pending.len() == 32 {
                write(&mut store, &mut pending);
            }
        }
        if let Some(record) = sampler.finish() {
            pending.push(crate::recording::RecordedBatch {
                frame: None,
                records: vec![record],
            });
        }
        write(&mut store, &mut pending);
        store
            .finish(&Shared {
                accepted: samples,
                saved: samples,
                saved_source: samples,
                ..Shared::default()
            })
            .unwrap();
        drop(store);
        (capture.elapsed(), writing)
    }
    /// Local capture -> save benchmark. Run with:
    /// `cargo test --release --lib bench_staging_capture_and_import -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_staging_capture_and_import() {
        use std::time::Instant;
        let packets = bench_packets();
        let samples = packets as u64 * 800;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("final.db");
        let mut workspace = CaptureWorkspace::new(target.to_str().unwrap()).unwrap();
        let (capture_time, writing) = capture_staging(&workspace, packets);
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let (db, wal) = (
            size(&workspace.database),
            size(&wal_path(&workspace.database)),
        );
        let save = Instant::now();
        workspace.save(|_, _| {}).unwrap();
        let save_time = save.elapsed();
        let (final_db, final_wal) = (size(&target), size(&wal_path(&target)));
        let rows: u64 = rusqlite::Connection::open(&target)
            .unwrap()
            .query_row("SELECT count(*) FROM measurements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, samples);
        println!("packets={packets} samples={samples}");
        println!(
            "capture_total_s={:.3} (decode+resample+write)",
            capture_time.as_secs_f64()
        );
        println!(
            "capture_write_s={:.3} (insert_recorded only)",
            writing.as_secs_f64()
        );
        println!(
            "capture_samples_per_s={:.0}",
            samples as f64 / capture_time.as_secs_f64()
        );
        println!(
            "capture_write_samples_per_s={:.0}",
            samples as f64 / writing.as_secs_f64()
        );
        println!(
            "capture_db_bytes={db} capture_wal_bytes={wal} staging_total_bytes={}",
            db + wal
        );
        println!("save_s={:.3}", save_time.as_secs_f64());
        println!("final_db_bytes={final_db} final_wal_bytes={final_wal} measurements_rows={rows}");
        println!(
            "bytes_per_sample staging={:.1} target={:.1}",
            (db + wal) as f64 / samples as f64,
            (final_db + final_wal) as f64 / samples as f64
        );
    }
    #[derive(Clone, Copy, PartialEq)]
    enum Checkpoint {
        Truncate,
        Passive,
    }
    #[derive(Clone, Copy, Default)]
    struct Variant {
        checkpoint: Option<Checkpoint>,
        journal_delete: bool,
        synchronous_normal: bool,
        defer_indexes: bool,
    }
    struct Timing {
        total: std::time::Duration,
        commit: std::time::Duration,
        close: std::time::Duration,
        peak_wal: u64,
        target_bytes: u64,
        checkpoint: std::time::Duration,
        wal_after_checkpoint: u64,
    }
    /// Test-only copy of `storage::import_capture` with tunable target settings.
    fn import_variant(source: &Path, target: &Path, variant: Variant) -> Timing {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::time::Instant;
        let started = Instant::now();
        let peak = std::sync::Arc::new(AtomicU64::new(0));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let poller = {
            let (peak, stop, wal) = (peak.clone(), stop.clone(), wal_path(target));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
                    peak.fetch_max(len, Ordering::Relaxed);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            })
        };
        let mut conn = rusqlite::Connection::open(target).unwrap();
        let journal = if variant.journal_delete {
            "DELETE"
        } else {
            "WAL"
        };
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys=ON; PRAGMA journal_mode={journal};"
        ))
        .unwrap();
        if variant.synchronous_normal {
            conn.execute_batch("PRAGMA synchronous=NORMAL;").unwrap();
        }
        if variant.checkpoint.is_some() {
            conn.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
        }
        conn.execute(
            "ATTACH DATABASE ?1 AS pending",
            [crate::network::read_only_uri(source).unwrap()],
        )
        .unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        crate::storage::initialize_schema(&tx).unwrap();
        if variant.defer_indexes {
            tx.execute_batch(
                "DROP INDEX measurements_session; DROP INDEX measurements_frame; DROP INDEX measurements_end_frame_nn;",
            )
            .unwrap();
        }
        tx.execute_batch(
            "CREATE TEMP TABLE session_map(old_id INTEGER PRIMARY KEY,new_id INTEGER NOT NULL);",
        )
        .unwrap();
        let columns_for = |table: &str| -> Vec<String> {
            tx.prepare(&format!("PRAGMA pending.table_info({table})"))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .into_iter()
                .filter(|n| n != "id")
                .collect()
        };
        let session_columns = columns_for("sessions").join(",");
        let old_ids = tx
            .prepare("SELECT id FROM pending.sessions ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        for old in old_ids {
            tx.execute(&format!("INSERT INTO main.sessions({session_columns}) SELECT {session_columns} FROM pending.sessions WHERE id=?1"), [old]).unwrap();
            tx.execute(
                "INSERT INTO session_map VALUES (?1,?2)",
                [old, tx.last_insert_rowid()],
            )
            .unwrap();
        }
        let offset: i64 = tx
            .query_row("SELECT coalesce(max(id),0) FROM main.frames", [], |r| {
                r.get(0)
            })
            .unwrap();
        let frame_columns = columns_for("frames");
        let frame_select = frame_columns
            .iter()
            .map(|n| {
                if n == "session_id" {
                    "s.new_id".into()
                } else {
                    format!("f.{n}")
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        tx.execute(&format!("INSERT INTO main.frames(id,{}) SELECT f.id+?1,{frame_select} FROM pending.frames f JOIN session_map s ON s.old_id=f.session_id", frame_columns.join(",")), [offset]).unwrap();
        let measurement_columns = columns_for("measurements");
        let measurement_select = measurement_columns
            .iter()
            .map(|n| match n.as_str() {
                "session_id" => "s.new_id".into(),
                "frame_id" | "end_frame_id" => {
                    format!("CASE WHEN m.{n} IS NULL THEN NULL ELSE m.{n}+?1 END")
                }
                _ => format!("m.{n}"),
            })
            .collect::<Vec<_>>()
            .join(",");
        let mut last = 0_i64;
        loop {
            let end: Option<i64> = tx.query_row("SELECT max(id) FROM (SELECT id FROM pending.measurements WHERE id>?1 ORDER BY id LIMIT 4096)", [last], |r| r.get(0)).unwrap();
            let Some(end) = end else { break };
            tx.execute(&format!("INSERT INTO main.measurements({}) SELECT {measurement_select} FROM pending.measurements m JOIN session_map s ON s.old_id=m.session_id WHERE m.id>?2 AND m.id<=?3 ORDER BY m.id", measurement_columns.join(",")), rusqlite::params![offset, last, end]).unwrap();
            last = end;
        }
        let commit = Instant::now();
        if variant.defer_indexes {
            tx.execute_batch("CREATE INDEX measurements_session ON measurements(session_id); CREATE INDEX measurements_frame ON measurements(frame_id); CREATE INDEX measurements_end_frame_nn ON measurements(end_frame_id) WHERE end_frame_id IS NOT NULL;").unwrap();
        }
        tx.commit().unwrap();
        let commit = commit.elapsed();
        let checkpoint_started = Instant::now();
        if let Some(mode) = variant.checkpoint {
            let mode = match mode {
                Checkpoint::Truncate => "TRUNCATE",
                Checkpoint::Passive => "PASSIVE",
            };
            let (busy, _log, _done): (i64, i64, i64) = conn
                .query_row(&format!("PRAGMA main.wal_checkpoint({mode})"), [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .unwrap();
            assert_eq!(busy, 0);
        }
        let checkpoint = checkpoint_started.elapsed();
        let wal_after_checkpoint = std::fs::metadata(wal_path(target))
            .map(|m| m.len())
            .unwrap_or(0);
        let close = Instant::now();
        conn.close().map_err(|(_, e)| e).unwrap();
        let close = close.elapsed();
        stop.store(true, Ordering::Relaxed);
        poller.join().unwrap();
        Timing {
            total: started.elapsed(),
            commit,
            close,
            peak_wal: peak.load(Ordering::Relaxed),
            target_bytes: std::fs::metadata(target).unwrap().len(),
            checkpoint,
            wal_after_checkpoint,
        }
    }
    fn copy_staging(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for name in ["capture.db", "capture.db-wal"] {
            std::fs::copy(from.join(name), to.join(name)).unwrap();
        }
    }
    fn assert_target_counts(target: &Path, samples: u64, frames: u64) {
        let c = rusqlite::Connection::open(target).unwrap();
        let counts: (u64, u64) = c
            .query_row(
                "SELECT (SELECT count(*) FROM measurements),(SELECT count(*) FROM frames)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (samples, frames));
        let indexes: u64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name LIKE 'measurements_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 3);
    }
    /// Where does save time go? Run with:
    /// `cargo test --release --lib bench_import_breakdown -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_import_breakdown() {
        use std::time::Instant;
        let packets = bench_packets();
        let samples = packets as u64 * 800;
        let dir = tempfile::tempdir().unwrap();
        let workspace =
            CaptureWorkspace::new(dir.path().join("unused.db").to_str().unwrap()).unwrap();
        capture_staging(&workspace, packets);
        let staging = workspace.directory.clone();
        println!("packets={packets} samples={samples}");
        let fresh = |name: &str| {
            let d = dir.path().join(name);
            copy_staging(&staging, &d);
            d
        };
        // 1a. import_capture as-is (commit and close are not separable; peak WAL polled).
        {
            let d = fresh("v1a");
            let target = d.join("final.db");
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let peak = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let poller = {
                let (stop, peak, wal) = (stop.clone(), peak.clone(), wal_path(&target));
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
                        peak.fetch_max(len, std::sync::atomic::Ordering::Relaxed);
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                })
            };
            let t = Instant::now();
            crate::storage::import_capture(&d.join("capture.db"), &target, |_, _| {}).unwrap();
            let total = t.elapsed();
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            poller.join().unwrap();
            assert_target_counts(&target, samples, packets as u64);
            println!(
                "RESULT 1a import_capture total_s={:.3} peak_wal={} target_bytes={}",
                total.as_secs_f64(),
                peak.load(std::sync::atomic::Ordering::Relaxed),
                std::fs::metadata(&target).unwrap().len()
            );
        }
        let variants = [
            ("1b baseline(copy)", Variant::default()),
            (
                "2 journal=DELETE",
                Variant {
                    journal_delete: true,
                    ..Variant::default()
                },
            ),
            (
                "3 deferred indexes",
                Variant {
                    defer_indexes: true,
                    ..Variant::default()
                },
            ),
            (
                "4 synchronous=NORMAL",
                Variant {
                    synchronous_normal: true,
                    ..Variant::default()
                },
            ),
        ];
        for (i, (name, variant)) in variants.into_iter().enumerate() {
            let d = fresh(&format!("v{i}"));
            let target = d.join("final.db");
            let timing = import_variant(&d.join("capture.db"), &target, variant);
            assert_target_counts(&target, samples, packets as u64);
            println!(
                "RESULT {name} total_s={:.3} commit_s={:.3} close_s={:.3} peak_wal={} target_bytes={}",
                timing.total.as_secs_f64(),
                timing.commit.as_secs_f64(),
                timing.close.as_secs_f64(),
                timing.peak_wal,
                timing.target_bytes
            );
        }
    }
    fn median(values: &[f64]) -> f64 {
        let mut v = values.to_vec();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    }
    /// Auto-checkpoint in commit vs deferred checkpoint. Run with:
    /// `cargo test --release --lib bench_import_checkpoint -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_import_checkpoint() {
        use std::time::Instant;
        const RUNS: usize = 5;
        let packets = bench_packets();
        let samples = packets as u64 * 800;
        let dir = tempfile::tempdir().unwrap();
        let workspace =
            CaptureWorkspace::new(dir.path().join("unused.db").to_str().unwrap()).unwrap();
        capture_staging(&workspace, packets);
        let staging = workspace.directory.clone();
        // Pre-populated target for the append scenario.
        let base = dir.path().join("base");
        std::fs::create_dir_all(&base).unwrap();
        crate::storage::import_capture(
            &staging.join("capture.db"),
            &base.join("final.db"),
            |_, _| {},
        )
        .unwrap();
        assert_target_counts(&base.join("final.db"), samples, packets as u64);
        println!(
            "packets={packets} samples={samples} base_db_bytes={} base_wal_bytes={}",
            std::fs::metadata(base.join("final.db")).unwrap().len(),
            std::fs::metadata(wal_path(&base.join("final.db")))
                .map(|m| m.len())
                .unwrap_or(0)
        );
        let names = ["A import_capture", "B TRUNCATE", "C PASSIVE"];
        let scenarios = ["fresh", "append"];
        let mut totals = vec![vec![Vec::new(); 3]; 2];
        let mut meta = vec![vec![(0_u64, 0_u64, 0_u64); 3]; 2];
        for run in 0..RUNS {
            for (si, scenario) in scenarios.iter().enumerate() {
                for vi in 0..3 {
                    let d = dir.path().join(format!("r{run}_{si}_{vi}"));
                    copy_staging(&staging, &d);
                    let target = d.join("final.db");
                    if si == 1 {
                        std::fs::copy(base.join("final.db"), &target).unwrap();
                        let base_wal = wal_path(&base.join("final.db"));
                        if base_wal.exists() {
                            std::fs::copy(base_wal, wal_path(&target)).unwrap();
                        }
                    }
                    let (total, commit, ckpt, wal_left);
                    if vi == 0 {
                        let t = Instant::now();
                        crate::storage::import_capture(&d.join("capture.db"), &target, |_, _| {})
                            .unwrap();
                        total = t.elapsed();
                        (commit, ckpt, wal_left) = (None, None, 0);
                    } else {
                        let mode = if vi == 1 {
                            Checkpoint::Truncate
                        } else {
                            Checkpoint::Passive
                        };
                        let t = import_variant(
                            &d.join("capture.db"),
                            &target,
                            Variant {
                                checkpoint: Some(mode),
                                ..Variant::default()
                            },
                        );
                        total = t.total;
                        (commit, ckpt, wal_left) =
                            (Some(t.commit), Some(t.checkpoint), t.wal_after_checkpoint);
                    }
                    let mult = 1 + si as u64;
                    assert_target_counts(&target, samples * mult, packets as u64 * mult);
                    let target_bytes = std::fs::metadata(&target).unwrap().len();
                    let wal_final = std::fs::metadata(wal_path(&target))
                        .map(|m| m.len())
                        .unwrap_or(0);
                    println!(
                        "RUN {run} {scenario} {} total_s={:.3} commit_s={} checkpoint_s={} wal_left_before_close={wal_left} wal_after_close={wal_final} target_bytes={target_bytes}",
                        names[vi],
                        total.as_secs_f64(),
                        commit.map_or("n/a".into(), |c| format!("{:.3}", c.as_secs_f64())),
                        ckpt.map_or("n/a".into(), |c| format!("{:.3}", c.as_secs_f64())),
                    );
                    totals[si][vi].push(total.as_secs_f64());
                    meta[si][vi] = (target_bytes, wal_left, wal_final);
                    std::fs::remove_dir_all(&d).unwrap();
                }
            }
        }
        for (si, scenario) in scenarios.iter().enumerate() {
            let a = median(&totals[si][0]);
            for vi in 0..3 {
                let v = &totals[si][vi];
                let min = v.iter().cloned().fold(f64::MAX, f64::min);
                let max = v.iter().cloned().fold(0.0, f64::max);
                let med = median(v);
                println!(
                    "SUMMARY {scenario} {} median_s={med:.3} min_s={min:.3} max_s={max:.3} vs_A={:+.1}% target_bytes={} wal_left_before_close={} wal_after_close={}",
                    names[vi],
                    (med / a - 1.0) * 100.0,
                    meta[si][vi].0,
                    meta[si][vi].1,
                    meta[si][vi].2
                );
            }
        }
    }
    #[test]
    fn staging_rows_survive_without_checkpoint_for_fresh_readers() {
        let dir = tempfile::tempdir().unwrap();
        let workspace =
            CaptureWorkspace::new(dir.path().join("final.db").to_str().unwrap()).unwrap();
        populate_staging(&workspace.database, 3);
        let c = crate::network::read_database(&workspace.database).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM measurements", [], |r| r
                .get::<_, u64>(0))
                .unwrap(),
            2400
        );
        assert!(
            std::fs::metadata(wal_path(&workspace.database))
                .unwrap()
                .len()
                > 0
        );
    }
    #[test]
    fn discard_removes_only_this_run_and_drop_retains_cache() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("final.db");
        populate(&target, 1);
        let a = CaptureWorkspace::new(target.to_str().unwrap()).unwrap();
        let b = CaptureWorkspace::new(target.to_str().unwrap()).unwrap();
        populate(&a.database, 1);
        populate(&b.database, 1);
        let retained = b.database.clone();
        drop(b);
        a.discard().unwrap();
        assert!(retained.exists());
        assert!(target.exists());
        assert!(!a.directory.exists());
    }
}
