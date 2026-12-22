use anyhow::{ensure, Context, Result};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};
use uuid::Uuid;

fn create_group(parent: &Path) -> Result<PathBuf> {
    fs::create_dir_all(parent)?;
    let group = parent.join(Uuid::now_v7().to_string());
    fs::create_dir(&group)?;
    Ok(group)
}

fn segment(group: &Path) -> PathBuf {
    group.join(format!("{}.db", Uuid::now_v7()))
}

pub fn new_session(root: &Path) -> PathBuf {
    // The writer creates the directory only after the source becomes ready.
    let group = root.join("sessions").join(Uuid::now_v7().to_string());
    segment(&group)
}

fn groups(parent: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = vec![];
    if !parent.try_exists()? {
        return Ok(entries);
    }
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && Uuid::parse_str(&entry.file_name().to_string_lossy()).is_ok()
        {
            entries.push(entry.path());
        }
    }
    Ok(entries)
}

fn segments(group: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(group)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file()
            && path.extension().is_some_and(|ext| ext == "db")
            && path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|id| Uuid::parse_str(id).is_ok())
        {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

/// Accept either a collection (sessions/pending), one capture, or a downloaded file.
pub fn list_files(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.try_exists()? {
        return Ok(vec![]);
    }
    if root.is_file() {
        return Ok(vec![root.to_owned()]);
    }
    let mut paths = segments(root)?;
    for group in groups(root)? {
        paths.extend(segments(&group)?);
    }
    paths.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    Ok(paths)
}

pub struct CaptureWorkspace {
    pub target: PathBuf,
    pub directory: PathBuf,
    pub database: PathBuf,
    _lock: File,
    published: bool,
    previous: Vec<PathBuf>,
}

fn lock(group: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .open(group.join(".lock"))?;
    file.try_lock().context("采集目录正在使用")?;
    Ok(file)
}

impl CaptureWorkspace {
    pub fn new(target: &str) -> Result<Self> {
        let target = std::path::absolute(target)?;
        let directory = create_group(&target.join("pending"))?;
        let _lock = File::create_new(directory.join(".lock"))?;
        _lock.try_lock()?;
        Ok(Self {
            database: segment(&directory),
            directory,
            target,
            _lock,
            published: false,
            previous: Vec::new(),
        })
    }
    pub fn next_segment(&mut self, initialized: bool) {
        if initialized {
            self.previous.push(self.database.clone());
        }
        self.database = segment(&self.directory);
    }
    // A failed reconnect may never create a file. The previous segments still
    // belong to the unresolved group and must remain publishable.
    pub fn skip_unopened_segment(&mut self) {
        if let Some(previous) = self.previous.pop() {
            self.database = previous;
        }
    }
    pub fn suggested_name(&self) -> Result<String> {
        let conn = rusqlite::Connection::open_with_flags(
            &self.database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(conn.query_row(
            "SELECT started_at,coalesce(ended_at,started_at) FROM sessions",
            [],
            |r| {
                Ok(format!(
                    "{} - {}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?
                ))
            },
        )?)
    }
    pub fn save(&mut self, progress: impl Fn(u64, u64)) -> Result<Option<String>> {
        if self.published {
            return Ok(None);
        }
        let files = segments(&self.directory)?;
        ensure!(
            !files.is_empty()
                && files.contains(&self.database)
                && self.previous.iter().all(|f| files.binary_search(f).is_ok()),
            "缺少暂存数据"
        );
        let total = files.len() as u64;
        for (i, file) in files.iter().enumerate() {
            crate::storage::finalize_file(file)?;
            progress(i as u64 + 1, total);
        }
        let parent = self.target.join("sessions");
        fs::create_dir_all(&parent)?;
        let dest = parent.join(self.directory.file_name().unwrap());
        ensure!(!dest.try_exists()?, "目标已存在");
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        fs::rename(&self.directory, &dest).context("发布会话目录失败，暂存数据已保留")?;
        self.published = true;
        #[cfg(unix)]
        if let Err(e) = File::open(&parent).and_then(|p| p.sync_all()) {
            return Ok(Some(format!("目录已发布，同步失败：{e}")));
        }
        Ok(None)
    }
    pub fn discard(&self) -> Result<()> {
        ensure!(!self.published, "不能丢弃已保存会话");
        fs::remove_dir_all(&self.directory)?;
        Ok(())
    }
}

pub fn pending(root: &Path) -> Result<Vec<String>> {
    Ok(groups(&root.join("pending"))?
        .into_iter()
        .filter(|p| lock(p).is_ok())
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect())
}

pub fn resolve_pending(root: &Path, id: Uuid, save: bool) -> Result<()> {
    let directory = root.join("pending").join(id.to_string());
    ensure!(directory.symlink_metadata()?.is_dir(), "无效暂存目录");
    let _lock = lock(&directory)?;
    let mut previous = segments(&directory)?;
    let database = previous.pop().unwrap_or_default();
    let mut workspace = CaptureWorkspace {
        directory,
        database,
        target: root.into(),
        _lock,
        previous,
        published: false,
    };
    if save {
        if let Some(warning) = workspace.save(|_, _| {})? {
            eprintln!("{warning}")
        }
    } else {
        workspace.discard()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_publishes_all_committed_segments_once() {
        let root = tempfile::tempdir().unwrap();
        let mut workspace = CaptureWorkspace::new(root.path().to_str().unwrap()).unwrap();
        let id = workspace
            .directory
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        for i in 0..2 {
            if i > 0 {
                workspace.next_segment(true);
            }
            let info = crate::source::SessionInfo {
                device: "synthetic".into(),
                transport: "mock",
                calibration: vec![],
                received: chrono::Utc::now(),
                name: None,
            };
            let _store =
                crate::storage::Store::open(workspace.database.to_str().unwrap(), &info).unwrap();
        }
        drop(workspace);
        resolve_pending(root.path(), id, true).unwrap();
        assert!(resolve_pending(root.path(), id, true).is_err());
        let files = list_files(&root.path().join("sessions")).unwrap();
        assert_eq!(files.len(), 2);
        for file in files {
            let meta = crate::storage::session_metadata(&file).unwrap();
            assert_eq!(meta.outcome.as_deref(), Some("incomplete"));
            assert!(meta.ended_at.is_some());
        }
    }

    #[test]
    fn recovery_requires_an_idle_capture_and_an_explicit_choice() {
        let root = tempfile::tempdir().unwrap();
        let workspace = CaptureWorkspace::new(root.path().to_str().unwrap()).unwrap();
        let id = workspace
            .directory
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(resolve_pending(root.path(), id, false).is_err());
        drop(workspace);
        assert_eq!(pending(root.path()).unwrap(), [id.to_string()]);
        assert!(resolve_pending(root.path(), id, true).is_err());
        resolve_pending(root.path(), id, false).unwrap();
        assert!(pending(root.path()).unwrap().is_empty());
    }
}
