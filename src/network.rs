//! Versioned LAN API with optimistic configuration control and pinned exports.
use crate::{
    history::Bucket,
    runtime::{Runtime, Shared, State},
    Args,
};
use anyhow::{Context, Result};
use axum::{
    extract::{Path, Query, State as WebState},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Live {
    pub version: u32,
    pub instance: String,
    pub session_id: Option<String>,
    pub state: State,
    pub device: Option<String>,
    pub received: u64,
    pub accepted: u64,
    pub saved: u64,
    #[serde(default)]
    pub saved_source: u64,
    #[serde(default)]
    pub records: u64,
    #[serde(default)]
    pub buffered_bytes: usize,
    #[serde(default)]
    pub writing_bytes: usize,
    #[serde(default)]
    pub committed_bytes: u64,
    #[serde(default)]
    pub duration_secs: f64,
    #[serde(default)]
    pub config: crate::recording::Config,
    pub gaps: u64,
    pub invalid: u64,
    pub dropped: u64,
    pub error: Option<String>,
    pub rate: f64,
    pub updated_at: String,
    pub latest: Option<Reading>,
    pub count: u64,
    pub averages: [f64; 3],
    pub peak_power: f64,
    pub buckets: Arc<Vec<Bucket>>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Reading {
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub voltage_v: f64,
    pub current_a: f64,
    pub power_w: f64,
    pub energy_wh: f64,
}
impl Live {
    fn snapshot(s: &Shared, instance: &str, rate: f64, id: Option<&str>) -> Self {
        Self {
            version: 2,
            instance: instance.into(),
            session_id: s.session_id.and(id.map(String::from)),
            state: s.state,
            device: s.device.clone(),
            received: s.received,
            accepted: s.accepted,
            saved: s.saved,
            saved_source: s.saved_source,
            records: s.records,
            buffered_bytes: s.buffered_bytes,
            writing_bytes: s.writing_bytes,
            committed_bytes: s.committed_bytes,
            duration_secs: s.duration_secs,
            config: s.config,
            gaps: s.gaps,
            invalid: s.invalid,
            dropped: s.dropped,
            error: s.error.clone(),
            rate,
            updated_at: chrono::Utc::now().to_rfc3339(),
            latest: s.metrics.latest.as_ref().map(|m| Reading {
                timestamp: m.timestamp,
                voltage_v: m.voltage_v,
                current_a: m.current_a,
                power_w: m.power_w,
                energy_wh: m.energy_wh,
            }),
            count: s.metrics.count,
            averages: [
                s.metrics.average_voltage,
                s.metrics.average_current,
                s.metrics.average_power,
            ],
            peak_power: s.metrics.peak_power,
            buckets: Arc::new(s.history.buckets()),
        }
    }
    pub fn shared(&self) -> Shared {
        let mut s = Shared {
            state: self.state,
            session_id: self.session_id.as_ref().map(|_| 1),
            device: self.device.clone(),
            received: self.received,
            accepted: self.accepted,
            saved: self.saved,
            saved_source: self.saved_source,
            records: self.records,
            buffered_bytes: self.buffered_bytes,
            writing_bytes: self.writing_bytes,
            committed_bytes: self.committed_bytes,
            duration_secs: self.duration_secs,
            config: self.config,
            gaps: self.gaps,
            invalid: self.invalid,
            dropped: self.dropped,
            error: self.error.clone(),
            history: Arc::new(crate::history::History::from_buckets(
                self.buckets.as_ref().clone(),
            )),
            ..Shared::default()
        };
        s.metrics = Arc::new(crate::domain::Metrics {
            latest: self.latest.as_ref().map(|m| crate::domain::Measurement {
                timestamp: m.timestamp,
                device_id: self.device.as_deref().unwrap_or_default().into(),
                voltage_v: m.voltage_v,
                current_a: m.current_a,
                power_w: m.power_w,
                energy_wh: m.energy_wh,
                status: "remote".into(),
                raw: vec![],
            }),
            count: self.count,
            average_voltage: self.averages[0],
            average_current: self.averages[1],
            average_power: self.averages[2],
            peak_power: self.peak_power,
        });
        s
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub device: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub saved: u64,
    pub outcome: Option<String>,
    pub name: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct HistoryResponse {
    pub session_id: String,
    pub data: crate::archive::Response,
}
#[derive(Default, Deserialize)]
struct Page {
    before: Option<String>,
}
#[derive(Default, Deserialize)]
struct MeasurementPage {
    before: Option<i64>,
}
struct Snapshot {
    live: Live,
    json: OnceLock<axum::body::Bytes>,
    binary: OnceLock<axum::body::Bytes>,
}
impl Snapshot {
    fn new(live: Live) -> Self {
        Self {
            live,
            json: OnceLock::new(),
            binary: OnceLock::new(),
        }
    }
}
#[derive(Clone)]
struct Active {
    id: String,
    barrier: crate::runtime::Barrier,
}
#[derive(Clone)]
struct Api {
    live: Arc<Mutex<Arc<Snapshot>>>,
    root: PathBuf,
    export: Arc<tokio::sync::Semaphore>,
    history: Arc<tokio::sync::Semaphore>,
    config: Arc<Mutex<ConfigState>>,
    barrier: Arc<Mutex<Option<Active>>>,
    rotations: Arc<Mutex<Option<RotateJob>>>,
    token: Option<String>,
    require_token: bool,
}
type ApiError = (StatusCode, String);
fn internal(e: impl std::fmt::Display) -> ApiError {
    eprintln!("API: {e}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "database operation failed".into(),
    )
}
async fn authorize(
    WebState(api): WebState<Api>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if api.require_token
        && !matches!(
            *request.method(),
            axum::http::Method::GET | axum::http::Method::HEAD
        )
    {
        let supplied = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "));
        if api.token.as_deref().is_none() || supplied != api.token.as_deref() {
            return (
                StatusCode::UNAUTHORIZED,
                "a configured Bearer token is required for writes",
            )
                .into_response();
        }
    }
    next.run(request).await
}
pub fn validate_session_id(id: &str) -> Result<()> {
    let parsed = uuid::Uuid::parse_str(id)?;
    anyhow::ensure!(
        parsed.get_version_num() == 7 && parsed.to_string() == id,
        "invalid session UUIDv7"
    );
    Ok(())
}
async fn session_path(api: &Api, id: &str) -> Result<PathBuf, ApiError> {
    validate_session_id(id).map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
    let directory = api.root.join("sessions");
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::workspace::list_files(&directory)
            .map_err(internal)?
            .into_iter()
            .find(|path| path.file_stem().and_then(|s| s.to_str()) == Some(id.as_str()))
            .ok_or_else(|| (StatusCode::NOT_FOUND, "session not found".into()))
    })
    .await
    .map_err(internal)?
}
// Fixed-width chart values avoid thousands of float-to-decimal conversions per
// request on ARMv6. The JSON representation remains the default public API.
const LIVE_MEDIA_TYPE: &str = "application/vnd.iot-power.live-v2";
const LIVE_MAGIC: &[u8; 8] = b"IPLIVE02";
fn encode_live(live: &Live) -> Result<Vec<u8>> {
    let mut header = live.clone();
    header.buckets = Arc::new(Vec::new());
    let json = serde_json::to_vec(&header)?;
    anyhow::ensure!(
        json.len() <= 16384 && live.buckets.len() <= 600,
        "live snapshot exceeds bounds"
    );
    let mut bytes = Vec::with_capacity(14 + json.len() + live.buckets.len() * 112);
    bytes.extend_from_slice(LIVE_MAGIC);
    bytes.extend_from_slice(&(json.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&(live.buckets.len() as u16).to_le_bytes());
    bytes.extend_from_slice(&json);
    for bucket in live.buckets.iter() {
        bytes.extend_from_slice(&bucket.time.to_le_bytes());
        bytes.extend_from_slice(&bucket.segment.to_le_bytes());
        for value in bucket.values {
            bytes.extend_from_slice(&value.count.to_le_bytes());
            for number in [value.mean, value.min, value.max] {
                bytes.extend_from_slice(&number.to_le_bytes());
            }
        }
    }
    Ok(bytes)
}
pub fn decode_live(bytes: &[u8]) -> Result<Live> {
    if !bytes.starts_with(LIVE_MAGIC) {
        return Ok(serde_json::from_slice(bytes)?);
    }
    anyhow::ensure!(bytes.len() >= 14, "truncated live header");
    let json_len = u32::from_le_bytes(bytes[8..12].try_into()?) as usize;
    let count = u16::from_le_bytes(bytes[12..14].try_into()?) as usize;
    anyhow::ensure!(
        json_len <= 16384 && count <= 600 && bytes.len() == 14 + json_len + count * 112,
        "invalid live lengths"
    );
    let mut live: Live = serde_json::from_slice(&bytes[14..14 + json_len])?;
    anyhow::ensure!(live.buckets.is_empty(), "duplicate live buckets");
    let (words, remainder) = bytes[14 + json_len..].as_chunks::<8>();
    anyhow::ensure!(remainder.is_empty(), "invalid live lengths");
    let mut next = 0;
    let mut word = || {
        let chunk = words.get(next).expect("validated live length");
        next += 1;
        u64::from_le_bytes(*chunk)
    };
    for _ in 0..count {
        let time = word() as i64;
        let segment = word();
        let values = std::array::from_fn(|_| crate::history::Stats {
            count: word(),
            mean: f64::from_bits(word()),
            min: f64::from_bits(word()),
            max: f64::from_bits(word()),
        });
        anyhow::ensure!(
            values.iter().all(|v| v.count > 0
                && [v.mean, v.min, v.max].iter().all(|n| n.is_finite())
                && v.min <= v.max),
            "invalid live statistics"
        );
        Arc::make_mut(&mut live.buckets).push(Bucket {
            time,
            segment,
            values,
        });
    }
    Ok(live)
}

async fn status(WebState(api): WebState<Api>, headers: axum::http::HeaderMap) -> Response {
    let snapshot = api.live.lock().unwrap().clone();
    let binary = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) == Some(LIVE_MEDIA_TYPE);
    let cache = if binary {
        &snapshot.binary
    } else {
        &snapshot.json
    };
    if let Some(bytes) = cache.get() {
        return (
            [(
                header::CONTENT_TYPE,
                if binary {
                    LIVE_MEDIA_TYPE
                } else {
                    "application/json"
                },
            )],
            bytes.clone(),
        )
            .into_response();
    }
    let encoded = if binary {
        encode_live(&snapshot.live)
    } else {
        serde_json::to_vec(&snapshot.live).map_err(Into::into)
    };
    match encoded {
        Ok(bytes) => {
            let bytes = cache.get_or_init(|| bytes.into()).clone();
            (
                [(
                    header::CONTENT_TYPE,
                    if binary {
                        LIVE_MEDIA_TYPE
                    } else {
                        "application/json"
                    },
                )],
                bytes,
            )
                .into_response()
        }
        Err(e) => internal(e).into_response(),
    }
}
async fn sessions(
    WebState(api): WebState<Api>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Session>>, ApiError> {
    tokio::task::spawn_blocking(move || -> Result<_> {
        let files = crate::workspace::list_files(&api.root.join("sessions"))?;
        let mut result = Vec::new();
        for path in files {
            let Some(id) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
                continue;
            };
            if page.before.as_ref().is_some_and(|before| id >= *before) {
                continue;
            }
            let metadata = crate::storage::session_metadata(&path)?;
            result.push(Session {
                id,
                device: metadata.device,
                started_at: metadata.started_at,
                ended_at: metadata.ended_at,
                saved: metadata.saved,
                outcome: metadata.outcome,
                name: metadata.name,
            });
            if result.len() == 50 {
                break;
            }
        }
        Ok(Json(result))
    })
    .await
    .map_err(internal)?
    .map_err(internal)
}
async fn delete_session_api(
    WebState(api): WebState<Api>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    if api.live.lock().unwrap().live.session_id.as_deref() == Some(&id) {
        return Err((
            StatusCode::CONFLICT,
            "active session cannot be deleted".into(),
        ));
    }
    let path = session_path(&api, &id).await?;
    tokio::task::spawn_blocking(move || {
        let metadata = crate::storage::session_metadata(&path)?;
        anyhow::ensure!(
            metadata.ended_at.is_some(),
            "unfinished session cannot be deleted"
        );
        crate::storage::delete_session(&path, 1)?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn measurements_api(
    WebState(api): WebState<Api>,
    Path(id): Path<String>,
    Query(page): Query<MeasurementPage>,
) -> Result<Json<Vec<crate::storage::MeasurementDetail>>, ApiError> {
    let permit = api.history.clone().try_acquire_owned().map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "history query in progress".into(),
        )
    })?;
    let path = session_path(&api, &id).await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::storage::read_measurements(&path, page.before.unwrap_or(i64::MAX), 100)
    })
    .await
    .map_err(internal)?
    .map(Json)
    .map_err(internal)
}
async fn session_history(
    WebState(api): WebState<Api>,
    Path(id): Path<String>,
    Query(query): Query<crate::archive::Query>,
) -> Result<Json<HistoryResponse>, ApiError> {
    query
        .validate()
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let path = session_path(&api, &id).await?;
    let permit = api.history.try_acquire_owned().map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "history query in progress".into(),
        )
    })?;
    let cancel = Arc::new(AtomicBool::new(false));
    let _guard = CancelExport(cancel.clone());
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::archive::read(&path, 1, &query, &cancel).map(|data| {
            Json(HistoryResponse {
                session_id: id,
                data,
            })
        })
    })
    .await
    .map_err(internal)?
    .map_err(internal)
}
#[derive(Deserialize)]
struct RotateRequest {
    action: String,
    name: Option<String>,
}
#[derive(Serialize)]
struct RotateResponse {
    old_session_id: String,
    new_session_id: Option<String>,
}
struct RotateJob {
    id: String,
    save: bool,
    name: String,
    reply: tokio::sync::oneshot::Sender<Result<Json<RotateResponse>, ApiError>>,
}
async fn rotate(
    WebState(api): WebState<Api>,
    Path(id): Path<String>,
    Json(req): Json<RotateRequest>,
) -> Result<Json<RotateResponse>, ApiError> {
    let save = match req.action.as_str() {
        "save" => true,
        "discard" => false,
        _ => return Err((StatusCode::BAD_REQUEST, "invalid action".into())),
    };
    let name = crate::storage::validate_session_name(&req.name.unwrap_or_default())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let (reply, received) = tokio::sync::oneshot::channel();
    {
        let mut config = api.config.lock().unwrap();
        if matches!(config.state.as_str(), "applying" | "rotating")
            || api.live.lock().unwrap().live.session_id.as_deref() != Some(&id)
        {
            return Err((
                StatusCode::CONFLICT,
                "session changed or operation in progress".into(),
            ));
        }
        config.state = "rotating".into();
        *api.rotations.lock().unwrap() = Some(RotateJob {
            id,
            save,
            name,
            reply,
        });
    }
    received.await.map_err(internal)?
}
struct CancelExport(Arc<AtomicBool>);
impl Drop for CancelExport {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
fn backup_snapshot(
    snapshot: rusqlite::Connection,
    target: &std::path::Path,
    id: &str,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut destination = rusqlite::Connection::open(target)?;
    {
        let backup = rusqlite::backup::Backup::new(&snapshot, &mut destination)?;
        loop {
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "export cancelled");
            match backup.step(128)? {
                rusqlite::backup::StepResult::Done => break,
                rusqlite::backup::StepResult::More => std::thread::yield_now(),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }
    destination.execute_batch("CREATE TABLE export_metadata(exported_at TEXT NOT NULL,source_session_id TEXT NOT NULL,partial INTEGER NOT NULL)")?;
    destination.execute(
        "INSERT INTO export_metadata VALUES(?1,?2,1)",
        rusqlite::params![chrono::Utc::now().to_rfc3339(), id],
    )?;
    Ok(())
}
async fn download(
    WebState(api): WebState<Api>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let path = session_path(&api, &id).await?;
    let permit = api.export.clone().try_acquire_owned().map_err(|_| {
        (
            StatusCode::CONFLICT,
            "another download is in progress".into(),
        )
    })?;
    let cancel = Arc::new(AtomicBool::new(false));
    let _guard = CancelExport(cancel.clone());
    let filename = format!("attachment; filename={id}.db");
    let (file, temporary, permit) = tokio::task::spawn_blocking(move || -> Result<_> {
        let active = api
            .barrier
            .lock()
            .unwrap()
            .clone()
            .filter(|active| active.id == id);
        if let Some(active) = active {
            let snapshot = active.barrier.snapshot()?;
            let temporary = tempfile::tempdir()?;
            let target = temporary.path().join("session.db");
            backup_snapshot(snapshot, &target, &id, &cancel)?;
            Ok((std::fs::File::open(target)?, Some(temporary), permit))
        } else {
            let current = api.live.lock().unwrap().clone();
            anyhow::ensure!(
                current.live.session_id.as_deref() != Some(&id)
                    || (matches!(current.live.state, State::Stopped | State::Fault)
                        && current.live.buffered_bytes == 0
                        && current.live.accepted == current.live.saved_source),
                "session is draining; retry after flush"
            );
            anyhow::ensure!(
                crate::storage::session_metadata(&path)?.ended_at.is_some(),
                "unfinished session cannot be downloaded without a capture barrier"
            );
            crate::storage::finalize_file(&path)?;
            let wal = PathBuf::from(format!("{}-wal", path.display()));
            anyhow::ensure!(
                !wal.exists() || wal.metadata()?.len() == 0,
                "uncheckpointed session cannot be downloaded directly"
            );
            Ok((std::fs::File::open(path)?, None, permit))
        }
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    let size = file.metadata().map_err(internal)?.len();
    let reader = tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file));
    let stream = futures_util::stream::unfold(
        (reader, temporary, permit),
        |(mut reader, temporary, permit)| async move {
            use futures_util::StreamExt;
            reader
                .next()
                .await
                .map(|chunk| (chunk, (reader, temporary, permit)))
        },
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/vnd.sqlite3".to_string()),
            (header::CONTENT_LENGTH, size.to_string()),
            (header::CONTENT_DISPOSITION, filename),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfigState {
    #[serde(flatten)]
    pub config: crate::recording::Config,
    pub revision: u64,
    pub state: String,
    pub pending: Option<crate::recording::Config>,
    pub error: Option<String>,
}
impl ConfigState {
    pub fn new(config: crate::recording::Config) -> Self {
        Self {
            config,
            revision: 0,
            state: "idle".into(),
            pending: None,
            error: None,
        }
    }
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigRequest {
    pub buffer_size_bytes: usize,
    pub sample_rate_hz: u32,
    pub revision: u64,
}
async fn get_config(WebState(api): WebState<Api>) -> Json<ConfigState> {
    Json(api.config.lock().unwrap().clone())
}
fn update_config(state: &mut ConfigState, request: ConfigRequest) -> Result<bool, ApiError> {
    let config = crate::recording::Config {
        buffer_size_bytes: request.buffer_size_bytes,
        sample_rate_hz: request.sample_rate_hz,
    }
    .validate()
    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    if request.revision != state.revision || matches!(state.state.as_str(), "applying" | "rotating")
    {
        return Err((
            StatusCode::CONFLICT,
            "configuration changed or an operation is already running".into(),
        ));
    }
    if config == state.config && state.state == "idle" {
        return Ok(false);
    }
    state.pending = Some(config);
    state.state = "applying".into();
    state.error = None;
    Ok(true)
}
async fn put_config(
    WebState(api): WebState<Api>,
    Json(request): Json<ConfigRequest>,
) -> Result<(StatusCode, Json<ConfigState>), ApiError> {
    let mut state = api.config.lock().unwrap();
    let changed = update_config(&mut state, request)?;
    Ok((
        if changed {
            StatusCode::ACCEPTED
        } else {
            StatusCode::OK
        },
        Json(state.clone()),
    ))
}
type CaptureOperation = (std::thread::JoinHandle<(Runtime, Result<()>)>, bool);
async fn supervise_control(
    mut source: impl FnMut() -> Box<dyn crate::source::DataSource>,
    api: &Api,
    usb: bool,
    instance: &str,
    should_stop: impl Fn() -> bool,
) -> Result<()> {
    let mut config = api.config.lock().unwrap().config;
    let mut database = crate::workspace::new_session(&api.root);
    let mut id = database.file_stem().unwrap().to_str().unwrap().to_string();
    let mut capture = Some(Runtime::start_config(
        source(),
        database.to_string_lossy().into_owned(),
        config,
    ));
    let mut shared = capture.as_ref().unwrap().shared.clone();
    let mut operation: Option<CaptureOperation> = None;
    let mut rotation: Option<RotateJob> = None;
    let mut rotation_waiting = false;
    let mut finalized = false;
    let mut discarded_capture = false;
    let mut retry = 2u64;
    let mut retry_at = None;
    let mut rate_at = Instant::now();
    let mut rate_count = 0;
    let mut rate = 0.0;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !should_stop() {
        tick.tick().await;
        if operation
            .as_ref()
            .is_some_and(|(handle, _)| handle.is_finished())
        {
            let (handle, applying) = operation.take().unwrap();
            let (old, result) = handle.join().expect("capture operation panicked");
            let summary = old.shared.lock().unwrap().clone();
            capture = Some(old);
            finalized = true;
            if rotation.is_some() {
                match result {
                    Ok(()) => {
                        retry_at = Some(Instant::now());
                        rotation_waiting = true;
                    }
                    Err(error) => {
                        let mut control = api.config.lock().unwrap();
                        control.state = "failed".into();
                        control.error = Some(format!("{error:#}"));
                        let _ = rotation.take().unwrap().reply.send(Err(internal(error)));
                    }
                }
            } else if applying {
                let mut control = api.config.lock().unwrap();
                match result {
                    Ok(()) => {
                        config = control.pending.take().unwrap();
                        control.config = config;
                        control.revision += 1;
                        control.state = "idle".into();
                        control.error = None;
                        retry_at = Some(Instant::now());
                    }
                    Err(error) => {
                        control.state = "failed".into();
                        control.error = Some(format!("{error:#}"));
                    }
                }
            } else if summary.storage_fault || result.is_err() {
                let mut control = api.config.lock().unwrap();
                if control.state != "applying" {
                    control.state = "failed".into();
                    control.error = result.err().map(|e| format!("{e:#}")).or(summary.error);
                }
            } else if usb {
                retry_at = Some(Instant::now() + Duration::from_secs(retry));
                retry = (retry * 2).min(30);
            }
        }
        if retry_at.is_some_and(|time| Instant::now() >= time) && operation.is_none() {
            database = crate::workspace::new_session(&api.root);
            id = database.file_stem().unwrap().to_str().unwrap().to_string();
            capture = Some(Runtime::start_config(
                source(),
                database.to_string_lossy().into_owned(),
                config,
            ));
            shared = capture.as_ref().unwrap().shared.clone();
            finalized = false;
            discarded_capture = false;
            retry_at = None;
            rate_count = 0;
            rate_at = Instant::now();
        }
        let state = shared.lock().unwrap().clone();
        if rotation_waiting && (state.session_id.is_some() || state.state == State::Fault) {
            let job = rotation.take().unwrap();
            rotation_waiting = false;
            api.config.lock().unwrap().state = "idle".into();
            let _ = job.reply.send(Ok(Json(RotateResponse {
                old_session_id: job.id,
                new_session_id: state.session_id.map(|_| id.clone()),
            })));
        }
        if rate_at.elapsed() >= Duration::from_secs(1) {
            rate =
                state.received.saturating_sub(rate_count) as f64 / rate_at.elapsed().as_secs_f64();
            rate_count = state.received;
            rate_at = Instant::now();
        }
        *api.live.lock().unwrap() = Arc::new(Snapshot::new(Live::snapshot(
            &state,
            instance,
            rate,
            Some(&id),
        )));
        *api.barrier.lock().unwrap() = if state.state == State::Capturing {
            capture.as_ref().and_then(|runtime| {
                state.session_id.map(|_| Active {
                    id: id.clone(),
                    barrier: runtime.barrier(),
                })
            })
        } else {
            None
        };
        if state.state == State::Capturing && state.accepted > 0 {
            retry = 2;
        }
        if operation.is_none() && rotation.is_none() {
            // A reconnect can change the current file after HTTP accepted the request.
            let request = api.rotations.lock().unwrap().take();
            if let Some(job) = request {
                if job.id == id {
                    rotation = Some(job);
                } else {
                    api.config.lock().unwrap().state = "idle".into();
                    let _ = job
                        .reply
                        .send(Err((StatusCode::CONFLICT, "session changed".into())));
                }
            }
        }
        let rotating = rotation.is_some() && !rotation_waiting;
        let applying = api.config.lock().unwrap().state == "applying";
        if operation.is_none()
            && (rotating
                || applying
                || (!finalized && matches!(state.state, State::Fault | State::Stopped)))
        {
            retry_at = None;
            *api.barrier.lock().unwrap() = None;
            let mut old = capture.take().unwrap();
            let rotate_data = rotation.as_ref().map(|job| (job.save, job.name.clone()));
            let path = database.clone();
            let was_discarded = discarded_capture;
            discarded_capture |= rotate_data.as_ref().is_some_and(|(save, _)| !save);
            operation = Some((
                std::thread::spawn(move || {
                    old.stop();
                    let result = (|| -> Result<()> {
                        if let Some((false, _)) = &rotate_data {
                            old.release_storage();
                            for suffix in ["", "-wal", "-shm"] {
                                let mut name = path.as_os_str().to_owned();
                                name.push(suffix);
                                match std::fs::remove_file(PathBuf::from(name)) {
                                    Ok(()) => {}
                                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                                    Err(error) => return Err(error.into()),
                                }
                            }
                            let _ = std::fs::remove_dir(path.parent().unwrap());
                        } else if !was_discarded {
                            old.ensure_saved()?;
                            if let Some((true, name)) = rotate_data {
                                crate::storage::update_session_name(&path, 1, &name)?;
                            }
                            if old.shared.lock().unwrap().session_id.is_some() {
                                crate::storage::finalize_file(&path)?;
                            }
                        }
                        Ok(())
                    })();
                    (old, result)
                }),
                applying,
            ));
        }
    }
    *api.barrier.lock().unwrap() = None;
    if let Some((handle, _)) = operation.take() {
        capture = Some(
            tokio::task::spawn_blocking(move || {
                handle.join().expect("capture operation panicked").0
            })
            .await?,
        );
    }
    if let Some(mut old) = capture.filter(|_| !discarded_capture) {
        tokio::task::spawn_blocking(move || {
            while let Err(error) = old.ensure_saved() {
                eprintln!("Shutdown flush failed; retaining buffers and retrying in 2s: {error:#}");
                std::thread::sleep(Duration::from_secs(2));
            }
            if old.shared.lock().unwrap().session_id.is_some() {
                crate::storage::finalize_file(&database)
            } else {
                Ok(())
            }
        })
        .await??;
    }
    Ok(())
}
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
pub fn run(args: &Args) -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(async {
        let addr = args
            .addr
            .unwrap_or_else(|| "127.0.0.1:8080".parse().unwrap());
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .context("bind service address")?;
        std::fs::create_dir_all(std::path::Path::new(&args.data_dir).join("sessions"))?;
        let instance = uuid::Uuid::now_v7().to_string();
        let api = Api {
            live: Arc::new(Mutex::new(Arc::new(Snapshot::new(Live::snapshot(
                &Shared::default(),
                &instance,
                0.0,
                None,
            ))))),
            root: PathBuf::from(&args.data_dir),
            export: Arc::new(tokio::sync::Semaphore::new(1)),
            history: Arc::new(tokio::sync::Semaphore::new(2)),
            config: Arc::new(Mutex::new(ConfigState::new(args.config()))),
            barrier: Arc::new(Mutex::new(None)),
            rotations: Arc::new(Mutex::new(None)),
            token: std::env::var("IOT_POWER_TOKEN")
                .ok()
                .filter(|token| !token.is_empty()),
            require_token: !addr.ip().is_loopback(),
        };
        let app = Router::new()
            .route("/api/v2/config", get(get_config).put(put_config))
            .route("/api/v2/status", get(status))
            .route("/api/v2/sessions", get(sessions))
            .route(
                "/api/v2/sessions/{id}",
                axum::routing::delete(delete_session_api),
            )
            .route("/api/v2/sessions/{id}/history", get(session_history))
            .route("/api/v2/sessions/{id}/measurements", get(measurements_api))
            .route("/api/v2/sessions/{id}/rotate", axum::routing::post(rotate))
            .route("/api/v2/sessions/{id}/download", get(download))
            .layer(axum::middleware::from_fn_with_state(api.clone(), authorize))
            .with_state(api.clone());
        let stopping = Arc::new(AtomicBool::new(false));
        let signal = stopping.clone();
        let mut server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    shutdown_signal().await;
                    signal.store(true, Ordering::Relaxed);
                })
                .await
        });
        eprintln!(
            "Service listening on {addr}; data directory={}",
            args.data_dir
        );
        let usb = args.usb || (!args.mock && args.replay.is_none() && args.port.is_none());
        supervise_control(
            || args.source(),
            &api,
            usb,
            &instance,
            || stopping.load(Ordering::Relaxed) || server.is_finished(),
        )
        .await?;
        match tokio::time::timeout(Duration::from_secs(3), &mut server).await {
            Ok(result) => {
                result??;
            }
            Err(_) => {
                server.abort();
            }
        }
        Ok(())
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compact_snapshot_roundtrips_and_rejects_truncation() {
        let mut shared = Shared::default();
        for (_, measurement) in crate::recording::tests::batch(0, 800).samples {
            Arc::make_mut(&mut shared.history).observe(&measurement);
            Arc::make_mut(&mut shared.metrics).observe(measurement);
        }
        let live = Live::snapshot(
            &shared,
            "test",
            10000.0,
            Some("019b99d3-1000-7000-8000-000000000000"),
        );
        let bytes = encode_live(&live).unwrap();
        assert_eq!(
            serde_json::to_value(decode_live(&bytes).unwrap()).unwrap(),
            serde_json::to_value(&live).unwrap()
        );
        for cut in [8, 13, bytes.len() - 1] {
            assert!(decode_live(&bytes[..cut]).is_err());
        }
        let mut invalid = bytes;
        invalid[12..14].copy_from_slice(&601u16.to_le_bytes());
        assert!(decode_live(&invalid).is_err());
    }
    #[test]
    fn session_identifiers_reject_paths_and_noncanonical_values() {
        assert!(validate_session_id(&uuid::Uuid::now_v7().to_string()).is_ok());
        for id in [
            "../../capture",
            "019B99D3-1000-7000-8000-000000000000",
            "019b99d3-1000-4000-8000-000000000000",
        ] {
            assert!(validate_session_id(id).is_err());
        }
    }
    #[test]
    fn database_reader_is_readonly_and_escapes_uri_characters() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(if cfg!(windows) {
            "capture#%.db"
        } else {
            "capture?#%.db"
        });
        drop(crate::storage::open_database(path.to_str().unwrap()).unwrap());
        let connection = crate::storage::read_connection(&path).unwrap();
        assert!(connection.execute("DELETE FROM sessions", []).is_err());
    }
    #[test]
    fn configuration_revision_and_idempotency() {
        let mut state = ConfigState::new(crate::recording::Config::default());
        let request = |rate, revision| ConfigRequest {
            buffer_size_bytes: 10_000_000,
            sample_rate_hz: rate,
            revision,
        };
        assert!(!update_config(&mut state, request(10000, 0)).unwrap());
        assert_eq!(
            update_config(&mut state, request(1000, 1)).unwrap_err().0,
            StatusCode::CONFLICT
        );
        assert!(update_config(&mut state, request(333, 0)).unwrap());
        assert_eq!(
            update_config(&mut state, request(1000, 0)).unwrap_err().0,
            StatusCode::CONFLICT
        );
    }
}
