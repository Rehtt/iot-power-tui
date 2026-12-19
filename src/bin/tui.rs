//! Terminal (ratatui/crossterm) frontend entry point.
use anyhow::{ensure, Context, Result};
use clap::Parser;
use crossterm::{
    event::{self, Event, KeyEventKind},
    execute,
    terminal::{enable_raw_mode, EnterAlternateScreen},
};
use iot_power_tui::{
    archive, client, network,
    operation::{begin_operation, Operation, OperationKind},
    runtime::{Runtime, State},
    source, ui, workspace, Args, TerminalGuard,
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::{
    io::stdout,
    time::{Duration, Instant},
};

fn main() -> Result<()> {
    let args = Args::parse();
    args.config().validate()?;
    ensure!(
        args.addr.is_none() || args.service || args.client,
        "--addr requires --service or --client"
    );
    ensure!(
        args.device.is_none() || args.usb || args.service,
        "--device requires USB"
    );
    if args.list_devices {
        return source::usb::list_devices();
    }
    if args.history {
        return show_history(&args.db);
    }
    if args.service {
        return network::run(&args);
    }
    if args.client {
        return client::run(&args);
    }
    ensure!(
        args.usb || args.mock || args.replay.is_some() || args.port.is_some(),
        "choose --usb, --mock, --replay, --port, --service or --client"
    );
    let workspace = workspace::CaptureWorkspace::new(&args.db)?;
    let cache = workspace.database.display().to_string();
    run_tui(&args, workspace).with_context(|| format!("未清理的采集缓存（若存在）：{cache}"))
}
fn show_history(path: &str) -> Result<()> {
    archive::browse(vec![std::path::PathBuf::from(path)])
}
fn run_tui(args: &Args, workspace: workspace::CaptureWorkspace) -> Result<()> {
    let target_label = workspace.target.display().to_string();
    let mut cache_label = workspace.database.display().to_string();
    let guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let mut config = args.config();
    let mut editor: Option<ui::ConfigEditor> = None;
    let mut runtime = Some(Runtime::start_staging(
        args.source(),
        cache_label.clone(),
        config,
    ));
    let mut shared = runtime.as_ref().unwrap().shared.clone();
    let mut workspace = Some(workspace);
    let mut totals = ui::Totals::default();
    let mut settings = ui::UiState::default();
    let progress = std::sync::Arc::new(std::sync::Mutex::new(ui::Progress::default()));
    let mut operation: Option<Operation> = None;
    let mut notice: Option<String> = None;
    let mut session_prompt: Option<ui::SessionPrompt> = None;
    let mut rate_at = Instant::now();
    let mut rate_count = 0;
    let mut rate = 0.0;
    let completion = loop {
        if operation
            .as_ref()
            .is_some_and(|job| job.handle.as_ref().unwrap().is_finished())
        {
            let mut job = operation.take().unwrap();
            let kind = job.kind.clone();
            let (returned_runtime, returned_workspace, result) = job
                .handle
                .take()
                .unwrap()
                .join()
                .map_err(|_| anyhow::anyhow!("background operation panicked"))?;
            runtime = Some(returned_runtime);
            workspace = Some(returned_workspace);
            match result {
                Ok(completion) if completion.exit => break completion,
                Ok(_) => {
                    if let OperationKind::Reconfigure(next) = kind {
                        totals.add(&shared.lock().unwrap());
                        config = next;
                        runtime = Some(Runtime::start_staging(
                            args.source(),
                            cache_label.clone(),
                            config,
                        ));
                        shared = runtime.as_ref().unwrap().shared.clone();
                        rate_at = Instant::now();
                        rate_count = 0;
                        rate = 0.0;
                        notice = None;
                    }
                    if matches!(&kind, OperationKind::Stop) {
                        session_prompt = Some(ui::SessionPrompt::new(
                            workspace.as_ref().unwrap().suggested_name()?,
                        ));
                    }
                    if matches!(kind, OperationKind::Rotate { .. }) {
                        let next_workspace = workspace::CaptureWorkspace::new(&target_label)?;
                        cache_label = next_workspace.database.display().to_string();
                        workspace = Some(next_workspace);
                        rate_at = Instant::now();
                        rate_count = 0;
                        rate = 0.0;
                        runtime = Some(Runtime::start_staging(
                            args.source(),
                            workspace.as_ref().unwrap().database.display().to_string(),
                            config,
                        ));
                        shared = runtime.as_ref().unwrap().shared.clone();
                    }
                    if matches!(kind, OperationKind::CheckEmpty) {
                        settings.dialog = Some(0);
                    }
                }
                Err(e) => {
                    notice = Some(format!("操作失败：{e:#}。可重试保存或选择不保存。"));
                    if let OperationKind::Reconfigure(next) = kind {
                        editor = Some(ui::ConfigEditor::new(next));
                        editor.as_mut().unwrap().error = notice.clone();
                    } else if let OperationKind::Rotate { name, .. } = kind {
                        session_prompt = Some(ui::SessionPrompt::new(name));
                    } else {
                        settings.dialog = Some(0);
                    }
                }
            }
        }
        let s = shared.lock().unwrap().clone();
        let mut current = totals.clone();
        current.add(&s);
        if rate_at.elapsed() >= Duration::from_secs(1) {
            rate = s.received.saturating_sub(rate_count) as f64 / rate_at.elapsed().as_secs_f64();
            rate_count = s.received;
            rate_at = Instant::now();
        }
        let snapshot = progress.lock().unwrap().clone();
        let frame_deadline = Instant::now() + Duration::from_millis(100);
        terminal.draw(|f| {
            ui::render(
                f,
                ui::View {
                    state: &s,
                    totals: &current,
                    settings: &settings,
                    rate,
                    target: &target_label,
                    remote: false,
                    cache: &cache_label,
                    progress: operation.as_ref().map(|_| &snapshot),
                    notice: notice.as_deref(),
                },
            );
            if let Some(edit) = &editor {
                edit.render(f);
            }
            if let Some(prompt) = &session_prompt {
                prompt.render(f);
            }
        })?;
        if !event::poll(frame_deadline.saturating_duration_since(Instant::now()))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press || operation.is_some() {
            continue;
        }
        if key.code == event::KeyCode::Char('h')
            && session_prompt.is_none()
            && editor.is_none()
            && settings.dialog.is_none()
        {
            archive::browse(vec![
                std::path::PathBuf::from(&target_label),
                std::path::PathBuf::from(&cache_label),
            ])?;
            enable_raw_mode()?;
            execute!(stdout(), EnterAlternateScreen)?;
            terminal.clear()?;
            continue;
        }
        if let Some(prompt) = &mut session_prompt {
            if let Some(choice) = prompt.key(key) {
                let name = prompt.name.clone();
                session_prompt = None;
                operation = Some(begin_operation(
                    runtime.take().unwrap(),
                    workspace.take().unwrap(),
                    OperationKind::Rotate {
                        save: choice == ui::SessionChoice::Save,
                        name,
                    },
                    progress.clone(),
                ));
            }
            continue;
        }
        let edit_result = editor.as_mut().and_then(|edit| edit.key(key));
        if editor.as_ref().is_some_and(|edit| edit.closed) {
            editor = None;
            continue;
        }
        if editor.is_some() && edit_result.is_none() {
            continue;
        }
        let kind = if let Some(next) = edit_result {
            editor = None;
            if next == config && s.state == State::Capturing {
                None
            } else {
                Some(OperationKind::Reconfigure(next))
            }
        } else {
            match settings.key(key) {
                ui::Action::Configure => {
                    editor = Some(ui::ConfigEditor::new(config));
                    None
                }
                ui::Action::None => None,
                ui::Action::Reset => {
                    runtime.as_ref().unwrap().reset_metrics();
                    None
                }
                ui::Action::RequestExit => {
                    if current.accepted == 0 {
                        Some(OperationKind::CheckEmpty)
                    } else {
                        settings.dialog = Some(0);
                        None
                    }
                }
                ui::Action::Finish(action) => Some(OperationKind::Finish(action)),
                ui::Action::StopRestart => Some(OperationKind::Stop),
            }
        };
        if let Some(kind) = kind {
            settings.dialog = None;
            progress.lock().unwrap().message = "准备处理…".into();
            operation = Some(begin_operation(
                runtime.take().unwrap(),
                workspace.take().unwrap(),
                kind,
                progress.clone(),
            ));
        }
    };
    totals.add(&shared.lock().unwrap());
    drop(terminal);
    drop(guard);
    println!("Capture: sessions={} received={} accepted={} staged={} saved={} missing_packets={} invalid={} dropped={} destination={}",totals.sessions,totals.received,totals.accepted,totals.staged,if completion.saved {totals.staged}else{0},totals.gaps,totals.invalid,totals.dropped,if completion.saved {target_label.as_str()}else{"discarded"});
    if let Some(warning) = completion.warning {
        eprintln!("{warning}");
    }
    ensure!(
        totals.error.is_none(),
        "{}",
        totals.error.unwrap_or_default()
    );
    Ok(())
}
