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
    /// Local capture -> save benchmark. Run with:
    /// `cargo test --release --lib bench_staging_capture_and_import -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_staging_capture_and_import() {
        use std::time::{Duration, Instant};
        let packets: u32 = std::env::var("BENCH_PACKETS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3750);
        let samples = packets as u64 * 800;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("final.db");
        let mut workspace = CaptureWorkspace::new(target.to_str().unwrap()).unwrap();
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
        let capture_time = capture.elapsed();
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
