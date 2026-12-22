//! Cancellable remote workers share immutable display snapshots with the terminal.
use crate::{
    network::{Live, Session},
    ui, Args, TerminalGuard,
};
use anyhow::{ensure, Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::{
    backend::CrosstermBackend,
    widgets::{Block, Borders, Clear, Paragraph},
    Terminal,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
#[derive(Clone, Default)]
enum HistoryView {
    #[default]
    List,
    Chart(Arc<crate::network::HistoryResponse>),
    Measurements {
        session_id: String,
        rows: Arc<Vec<crate::storage::MeasurementDetail>>,
    },
}
#[derive(Clone, Default)]
struct Remote {
    live: Option<Arc<Live>>,
    display: Arc<crate::runtime::Shared>,
    config: Option<crate::network::ConfigState>,
    config_busy: bool,
    seen: Option<Instant>,
    error: Option<String>,
    sessions: Arc<Vec<Session>>,
    message: String,
    downloading: bool,
    view: HistoryView,
    delete_status: Option<bool>,
}
enum Command {
    Sessions(Option<String>),
    History(String, crate::archive::Query),
    Measurements(String, Option<i64>),
    Delete(String),
    Download(String),
    Refresh,
    Rotate(String, bool, String),
    LoadConfig,
    ApplyConfig(crate::recording::Config, u64),
}
struct Workers {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
async fn cancelled(stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
async fn json<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
    limit: usize,
) -> Result<T> {
    let mut response = request.send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= limit, "response exceeds limit");
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}
async fn download(
    http: &reqwest::Client,
    base: &str,
    id: &str,
    dir: &Path,
    stop: Arc<AtomicBool>,
) -> Result<PathBuf> {
    crate::network::validate_session_id(id)?;
    tokio::fs::create_dir_all(dir)
        .await
        .context("create download directory")?;
    let mut response = http
        .get(format!("{base}/api/v2/sessions/{id}/download"))
        .timeout(Duration::from_secs(300))
        .send()
        .await?
        .error_for_status()?;
    let file = tempfile::Builder::new()
        .prefix(&format!("session-{id}-"))
        .suffix(".part")
        .tempfile_in(dir)?;
    let mut writer = tokio::fs::File::from_std(file.as_file().try_clone()?);
    while let Some(chunk) = response.chunk().await? {
        use tokio::io::AsyncWriteExt;
        ensure!(!stop.load(Ordering::Relaxed), "download cancelled");
        writer.write_all(&chunk).await?;
    }
    {
        use tokio::io::AsyncWriteExt;
        writer.flush().await?;
    }
    writer.sync_all().await?;
    drop(writer);
    let expected = id.to_owned();
    tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        let connection = crate::storage::read_connection(file.path())?;
        let check: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        ensure!(check == "ok", "invalid SQLite download");
        ensure!(
            connection
                .prepare("PRAGMA foreign_key_check")?
                .query([])?
                .next()?
                .is_none(),
            "invalid foreign keys"
        );
        let (count, id): (i64, i64) =
            connection.query_row("SELECT count(*),min(id) FROM sessions", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        ensure!(count == 1 && id == 1, "unexpected downloaded session");
        let partial: i64 = connection.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='export_metadata'",
            [],
            |row| row.get(0),
        )?;
        if partial > 0 {
            let source: String = connection.query_row(
                "SELECT source_session_id FROM export_metadata",
                [],
                |row| row.get(0),
            )?;
            ensure!(source == expected, "unexpected exported session");
        }
        drop(connection);
        ensure!(!stop.load(Ordering::Relaxed), "download cancelled");
        let directory = file.path().parent().expect("download directory");
        let preferred = directory.join(format!("{expected}.db"));
        let target = if preferred.exists() {
            directory.join(format!("{}.db", uuid::Uuid::now_v7()))
        } else {
            preferred
        };
        file.persist_noclobber(&target)?;
        Ok(target)
    })
    .await?
}
async fn execute(
    command: Command,
    http: &reqwest::Client,
    base: &str,
    dir: &Path,
    data: &Mutex<Remote>,
    (generation, request_generation): (&AtomicU64, u64),
    stop: Arc<AtomicBool>,
) -> Result<String> {
    match command {
        Command::Sessions(before) => {
            let mut request = http.get(format!("{base}/api/v2/sessions"));
            if let Some(before) = before {
                request = request.query(&[("before", before)]);
            }
            let sessions: Vec<Session> = json(request, 256 * 1024).await?;
            ensure!(sessions.len() <= 50, "oversized session page");
            for session in &sessions {
                crate::network::validate_session_id(&session.id)?;
            }
            let mut remote = data.lock().unwrap();
            if generation.load(Ordering::Relaxed) == request_generation {
                remote.sessions = Arc::new(sessions);
                remote.view = HistoryView::List;
            }
            Ok("↑/↓ 选择；d 下载；Delete 删除；Enter 波形；v 明细；Esc 返回".into())
        }
        Command::History(id, query) => {
            let response: crate::network::HistoryResponse = json(
                http.get(format!("{base}/api/v2/sessions/{id}/history"))
                    .query(&query),
                1024 * 1024,
            )
            .await?;
            ensure!(
                response.session_id == id && response.data.points.len() <= 2000,
                "invalid history response"
            );
            let mut remote = data.lock().unwrap();
            if generation.load(Ordering::Relaxed) == request_generation {
                remote.view = HistoryView::Chart(Arc::new(response));
            }
            Ok("历史波形已加载".into())
        }
        Command::Measurements(id, before) => {
            let mut request = http.get(format!("{base}/api/v2/sessions/{id}/measurements"));
            if let Some(before) = before {
                request = request.query(&[("before", before)]);
            }
            let rows: Vec<crate::storage::MeasurementDetail> = json(request, 256 * 1024).await?;
            ensure!(rows.len() <= 100, "oversized measurement page");
            let mut remote = data.lock().unwrap();
            if generation.load(Ordering::Relaxed) == request_generation {
                remote.view = HistoryView::Measurements {
                    session_id: id,
                    rows: Arc::new(rows),
                };
            }
            Ok("数值明细已加载".into())
        }
        Command::Delete(id) => {
            http.delete(format!("{base}/api/v2/sessions/{id}"))
                .timeout(Duration::from_secs(300))
                .send()
                .await?
                .error_for_status()?;
            let mut remote = data.lock().unwrap();
            Arc::make_mut(&mut remote.sessions).retain(|session| session.id != id);
            remote.view = HistoryView::List;
            Ok("会话已删除".into())
        }
        Command::Download(id) => {
            let path = download(http, base, &id, dir, stop).await?;
            Ok(format!("已下载：{}", path.display()))
        }
        Command::LoadConfig => {
            let config = json(http.get(format!("{base}/api/v2/config")), 16384).await?;
            data.lock().unwrap().config = Some(config);
            Ok("设置已读取".into())
        }
        Command::ApplyConfig(config, revision) => {
            let request = crate::network::ConfigRequest {
                buffer_size_bytes: config.buffer_size_bytes,
                sample_rate_hz: config.sample_rate_hz,
                revision,
            };
            http.put(format!("{base}/api/v2/config"))
                .json(&request)
                .send()
                .await?
                .error_for_status()?;
            loop {
                let state: crate::network::ConfigState =
                    json(http.get(format!("{base}/api/v2/config")), 16384).await?;
                let done = state.state != "applying";
                let error = state.error.clone();
                data.lock().unwrap().config = Some(state);
                if done {
                    if let Some(error) = error {
                        anyhow::bail!(error);
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok("设置已应用，新会话已开始".into())
        }
        Command::Rotate(id, save, name) => {
            http.post(format!("{base}/api/v2/sessions/{id}/rotate"))
                .timeout(Duration::from_secs(300))
                .json(&serde_json::json!({"action":if save{"save"}else{"discard"},"name":name}))
                .send()
                .await?
                .error_for_status()?;
            Ok("会话已切换".into())
        }
        Command::Refresh => Ok("实时数据每 200 ms 自动刷新".into()),
    }
}
pub fn run(args: &Args) -> Result<()> {
    let addr = args
        .addr
        .unwrap_or_else(|| "127.0.0.1:8080".parse().unwrap());
    let base = format!("http://{addr}");
    let shared = Arc::new(Mutex::new(Remote::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let refresh = Arc::new(AtomicBool::new(false));
    let generation = Arc::new(AtomicU64::new(0));
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(u64, Command)>(4);
    let (data, cancel, url, dir, current, refresh_requested) = (
        shared.clone(),
        stop.clone(),
        base.clone(),
        PathBuf::from(&args.download_dir),
        generation.clone(),
        refresh.clone(),
    );
    let handle = thread::spawn(move || {
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("network runtime");
        executor.block_on(async {
            let mut headers = reqwest::header::HeaderMap::new();
            if let Ok(token) = std::env::var("IOT_POWER_TOKEN") {
                if let Ok(mut value) =
                    reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
                {
                    value.set_sensitive(true);
                    headers.insert(reqwest::header::AUTHORIZATION, value);
                }
            }
            let http = reqwest::Client::builder()
                .no_proxy()
                .default_headers(headers)
                .connect_timeout(Duration::from_secs(2))
                .timeout(Duration::from_secs(3))
                .build()
                .expect("HTTP client");
            let polling = async {
                loop {
                    let result = async {
                        let mut response = http
                            .get(format!("{url}/api/v2/status"))
                            .header(reqwest::header::ACCEPT, "application/vnd.iot-power.live-v2")
                            .send()
                            .await?
                            .error_for_status()?;
                        let mut bytes = Vec::new();
                        while let Some(chunk) = response.chunk().await? {
                            ensure!(
                                bytes.len() + chunk.len() <= 512 * 1024,
                                "status exceeds limit"
                            );
                            bytes.extend_from_slice(&chunk);
                        }
                        let live = crate::network::decode_live(&bytes)?;
                        if let Some(id) = &live.session_id {
                            crate::network::validate_session_id(id)?;
                        }
                        ensure!(
                            live.version == 2 && live.buckets.len() <= 600,
                            "unsupported live response"
                        );
                        Ok::<_, anyhow::Error>(live)
                    }
                    .await;
                    {
                        let mut remote = data.lock().unwrap();
                        match result {
                            Ok(live) => {
                                if remote.live.as_ref().is_none_or(|old| {
                                    old.instance != live.instance
                                        || old.updated_at != live.updated_at
                                }) {
                                    remote.display = Arc::new(live.shared());
                                    remote.live = Some(Arc::new(live));
                                }
                                remote.seen = Some(Instant::now());
                                remote.error = None;
                            }
                            Err(error) => remote.error = Some(format!("离线：{error}")),
                        }
                    }
                    for _ in 0..8 {
                        if refresh_requested.swap(false, Ordering::Relaxed) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            };
            let commands = async {
                while let Some((request_generation, command)) = rx.recv().await {
                    if matches!(
                        command,
                        Command::Sessions(..) | Command::History(..) | Command::Measurements(..)
                    ) && current.load(Ordering::Relaxed) != request_generation
                    {
                        continue;
                    }
                    let downloading = matches!(command, Command::Download(_));
                    let deleting = matches!(command, Command::Delete(_));
                    let configuring = matches!(
                        command,
                        Command::ApplyConfig(..) | Command::Rotate(..) | Command::Delete(..)
                    );
                    let result = execute(
                        command,
                        &http,
                        &url,
                        &dir,
                        &data,
                        (&current, request_generation),
                        cancel.clone(),
                    )
                    .await;
                    let mut remote = data.lock().unwrap();
                    if downloading {
                        remote.downloading = false;
                    }
                    if configuring {
                        remote.config_busy = false;
                    }
                    if deleting {
                        remote.delete_status = Some(result.is_ok());
                    }
                    remote.message = match result {
                        Ok(message) => message,
                        Err(error) => format!("操作失败：{error:#}"),
                    };
                }
            };
            tokio::select! {_ = polling=>{},_ = commands=>{},_ = cancelled(&cancel)=>{}}
        });
        executor.shutdown_timeout(Duration::from_millis(100));
    });
    let workers = Workers {
        stop: stop.clone(),
        handle: Some(handle),
    };
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    let mut settings = ui::UiState::default();
    let mut history = false;
    let mut selection = 0usize;
    let mut editor: Option<ui::ConfigEditor> = None;
    let mut session_prompt: Option<(String, ui::SessionPrompt)> = None;
    let mut delete_dialog: Option<(String, String, u64, ui::DeletePrompt)> = None;
    let mut editor_revision = 0;
    let mut waiting_config = false;
    loop {
        let delete_result = if delete_dialog
            .as_ref()
            .is_some_and(|(_, _, _, prompt)| prompt.busy)
        {
            shared.lock().unwrap().delete_status.take()
        } else {
            None
        };
        if let Some(success) = delete_result {
            if success {
                delete_dialog = None;
                let mut remote = shared.lock().unwrap();
                selection = selection.min(remote.sessions.len().saturating_sub(1));
                remote.message = "删除成功，历史列表已更新".into();
            } else if let Some((_, _, _, prompt)) = delete_dialog.as_mut() {
                prompt.busy = false;
                prompt.error = Some(shared.lock().unwrap().message.clone());
            }
        }
        let frame_deadline = Instant::now() + Duration::from_millis(100);
        {
            let data = shared.lock().unwrap().clone();
            if waiting_config {
                if let Some(config) = &data.config {
                    let mut edit = ui::ConfigEditor::new(config.config);
                    edit.error = config.error.clone();
                    editor = Some(edit);
                    editor_revision = config.revision;
                    waiting_config = false;
                }
            }
            let state = data.display.as_ref();
            let mut totals = ui::Totals::default();
            totals.add(state);
            let fresh = data
                .seen
                .map(|t| format!("{:.1}s", t.elapsed().as_secs_f64()))
                .unwrap_or_else(|| "等待连接".into());
            let notice = format!(
                "{addr}  {}  更新距今 {fresh}  {}",
                data.error.as_deref().unwrap_or(
                    if data
                        .seen
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
                    {
                        "在线"
                    } else {
                        "等待连接 / 数据过期"
                    }
                ),
                format_args!("{} {}", data.message, state.error.as_deref().unwrap_or(""))
            );
            terminal.draw(|f| {
                ui::render(
                    f,
                    ui::View {
                        state,
                        totals: &totals,
                        settings: &settings,
                        rate: data.live.as_ref().map_or(0.0, |l| l.rate),
                        target: &base,
                        remote: true,
                        cache: "",
                        progress: None,
                        notice: Some(&notice),
                    },
                );
                if history {
                    let area = f.area();
                    f.render_widget(Clear, area);
                    let mut lines = vec![
                        "服务端会话 · ↑/↓ 选择 d 下载 Delete 删除 PgDn 下一页 r 最新 Esc 关闭".to_string(),
                        data.message.clone(),
                    ];
                    let visible = area.height.saturating_sub(4).max(1) as usize;
                    let offset = selection.saturating_sub(visible - 1);
                    for (i, s) in data.sessions.iter().enumerate().skip(offset).take(visible) {
                        lines.push(format!(
                            "{} #{} {} {} 条记录 {}",
                            if i == selection { ">" } else { " " },
                            s.id,
                            if s.name.is_empty() {format!("{} - {}", s.started_at, s.ended_at.as_deref().unwrap_or("采集中"))} else {s.name.clone()},
                            s.saved,
                            if s.ended_at.is_none() {
                                "未结束（下载为部分快照）"
                            } else {
                                s.outcome.as_deref().unwrap_or("unknown")
                            }
                        ));
                    }
                    if let Some(s) = data.sessions.get(selection) {
                        lines.push(format!("Enter 查看会话 #{} 历史图表数据", s.id));
                    }
                    f.render_widget(
                        Paragraph::new(lines.join("\n"))
                            .block(Block::default().borders(Borders::ALL).title("历史会话")),
                        area,
                    );
                }
                if history {
                    match &data.view {
                        HistoryView::List => {},
                        HistoryView::Chart(response) => crate::archive::render(f,&response.data,settings.metric),
                        HistoryView::Measurements{rows,..} => {
                            let mut text=String::from("数值明细（最新 100 条）\n时间 | 电压(V) | 电流(A) | 功率(W) | 能量(Wh) | 样本\n");
                            for row in rows.iter() {
                                let value=|number:Option<f64>| number.map(|value|format!("{value:.4}")).unwrap_or_else(||"—".into());
                                text.push_str(&format!("{} | {} | {} | {} | {} | {}\n",row.ts,value(row.voltage_v),value(row.current_a),value(row.power_w),value(row.energy_wh),row.samples));
                            }
                            f.render_widget(Paragraph::new(text).block(Block::default().borders(Borders::ALL).title("历史数值")),f.area());
                        }
                    }
                }
                if let Some((_, prompt)) = &session_prompt { prompt.render(f); }
                if let Some(edit) = &editor {
                    edit.render(f);
                }
                if let Some((id, name, records, prompt)) = &delete_dialog {
                    prompt.render(f, id, name, *records);
                }
            })?;
        }
        if !event::poll(frame_deadline.saturating_duration_since(Instant::now()))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.code == KeyCode::Char('c')
            && key
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL)
        {
            break;
        }
        if let Some((id, _, _, prompt)) = delete_dialog.as_mut() {
            if let Some(choice) = prompt.key(key) {
                match choice {
                    ui::DeleteChoice::Cancel => delete_dialog = None,
                    ui::DeleteChoice::Confirm => {
                        prompt.busy = true;
                        prompt.error = None;
                        let mut remote = shared.lock().unwrap();
                        remote.delete_status = None;
                        if !remote.config_busy
                            && tx
                                .try_send((
                                    generation.load(Ordering::Relaxed),
                                    Command::Delete(id.clone()),
                                ))
                                .is_ok()
                        {
                            remote.config_busy = true;
                            remote.message = format!("正在删除会话 #{id}…");
                        } else {
                            prompt.busy = false;
                            prompt.error = Some("操作队列忙，请稍后重试".into());
                        }
                    }
                }
            }
            continue;
        }
        if let Some((id, prompt)) = &mut session_prompt {
            if let Some(choice) = prompt.key(key) {
                if matches!(choice, ui::SessionChoice::Cancel) {
                    session_prompt = None;
                    continue;
                }
                let mut remote = shared.lock().unwrap();
                if !remote.config_busy
                    && tx
                        .try_send((
                            generation.load(Ordering::Relaxed),
                            Command::Rotate(
                                id.clone(),
                                matches!(choice, ui::SessionChoice::Save),
                                prompt.name.clone(),
                            ),
                        ))
                        .is_ok()
                {
                    remote.config_busy = true;
                    remote.message = "正在排空缓存并切换会话…".into();
                    session_prompt = None;
                }
            }
            continue;
        }
        if let Some(edit) = &mut editor {
            if let Some(config) = edit.key(key) {
                let mut remote = shared.lock().unwrap();
                if !remote.config_busy {
                    if tx
                        .try_send((
                            generation.load(Ordering::Relaxed),
                            Command::ApplyConfig(config, editor_revision),
                        ))
                        .is_ok()
                    {
                        remote.config_busy = true;
                        remote.message = "配置正在提交…".into();
                        editor = None;
                    } else {
                        edit.error = Some("操作队列忙，请稍后重试".into());
                    }
                }
            } else if edit.closed {
                editor = None;
            }
            continue;
        }
        if history {
            let data = shared.lock().unwrap();
            if let HistoryView::Chart(response) = &data.view {
                if let Some(query) = crate::archive::navigate(&response.data, key.code) {
                    let request = generation.fetch_add(1, Ordering::Relaxed) + 1;
                    let _ = tx.try_send((
                        request,
                        Command::History(response.session_id.clone(), query),
                    ));
                    continue;
                }
            }
        }
        let action = settings.key(key);
        if history && key.code == KeyCode::Delete {
            let data = shared.lock().unwrap();
            if !matches!(data.view, HistoryView::List) {
                continue;
            }
            if !data.config_busy {
                if let Some(session) = data.sessions.get(selection) {
                    let name = if session.name.is_empty() {
                        format!(
                            "{} - {}",
                            session.started_at,
                            session.ended_at.as_deref().unwrap_or("采集中")
                        )
                    } else {
                        session.name.clone()
                    };
                    delete_dialog = Some((
                        session.id.clone(),
                        name,
                        session.saved,
                        ui::DeletePrompt::new(),
                    ));
                }
            }
            continue;
        }
        if action == ui::Action::RequestExit {
            break;
        }
        let list = history && matches!(shared.lock().unwrap().view, HistoryView::List);
        let command = match key.code {
            KeyCode::Char('s') => {
                let data = shared.lock().unwrap();
                if !data.config_busy {
                    if let Some(id) = data.live.as_ref().and_then(|l| l.session_id.clone()) {
                        let name = data
                            .sessions
                            .iter()
                            .find(|s| s.id == id)
                            .map(|s| {
                                format!(
                                    "{} - {}",
                                    s.started_at,
                                    chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ")
                                )
                            })
                            .unwrap_or_else(|| {
                                chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ").to_string()
                            });
                        session_prompt = Some((id, ui::SessionPrompt::new(name)));
                    }
                }
                None
            }
            KeyCode::Char('c') => {
                let mut data = shared.lock().unwrap();
                if data.config_busy {
                    data.message = "配置正在应用，请等待".into();
                    None
                } else {
                    data.config = None;
                    waiting_config = true;
                    Some(Command::LoadConfig)
                }
            }
            KeyCode::Char('h') => {
                history = !history;
                generation.fetch_add(1, Ordering::Relaxed);
                shared.lock().unwrap().view = HistoryView::List;
                selection = 0;
                Some(Command::Sessions(None))
            }
            KeyCode::Esc => {
                generation.fetch_add(1, Ordering::Relaxed);
                let mut remote = shared.lock().unwrap();
                if matches!(remote.view, HistoryView::List) {
                    history = false;
                }
                remote.view = HistoryView::List;
                None
            }
            KeyCode::Down if list => {
                selection =
                    (selection + 1).min(shared.lock().unwrap().sessions.len().saturating_sub(1));
                None
            }
            KeyCode::Up if list => {
                selection = selection.saturating_sub(1);
                None
            }
            KeyCode::PageDown if list => {
                selection = 0;
                shared
                    .lock()
                    .unwrap()
                    .sessions
                    .last()
                    .map(|s| Command::Sessions(Some(s.id.clone())))
            }
            KeyCode::Enter if list => shared
                .lock()
                .unwrap()
                .sessions
                .get(selection)
                .map(|s| Command::History(s.id.clone(), crate::archive::Query::default())),
            KeyCode::Char('r') => {
                refresh.store(true, Ordering::Relaxed);
                selection = 0;
                Some(if history {
                    Command::Sessions(None)
                } else {
                    Command::Refresh
                })
            }
            KeyCode::Char('d') => {
                let data = shared.lock().unwrap();
                let id = if history {
                    match &data.view {
                        HistoryView::List => data.sessions.get(selection).map(|s| s.id.clone()),
                        HistoryView::Chart(response) => Some(response.session_id.clone()),
                        HistoryView::Measurements { session_id, .. } => Some(session_id.clone()),
                    }
                } else {
                    data.live.as_ref().and_then(|l| l.session_id.clone())
                };
                id.map(Command::Download)
            }
            KeyCode::Char('v') if list => shared
                .lock()
                .unwrap()
                .sessions
                .get(selection)
                .map(|s| Command::Measurements(s.id.clone(), None)),
            _ => None,
        };
        if let Some(command) = command {
            let downloading = matches!(command, Command::Download(_));
            let mut remote = shared.lock().unwrap();
            if downloading && remote.downloading {
                remote.message = "下载正在进行，请等待完成".into();
                continue;
            }
            let request = if matches!(
                &command,
                Command::Sessions(..) | Command::History(..) | Command::Measurements(..)
            ) {
                generation.fetch_add(1, Ordering::Relaxed) + 1
            } else {
                generation.load(Ordering::Relaxed)
            };
            if tx.try_send((request, command)).is_err() {
                remote.message = "网络操作队列忙，请稍后重试".into();
            } else if downloading {
                remote.downloading = true;
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    drop(terminal);
    drop(_guard);
    drop(workers);
    Ok(())
}
