//! Terminal (ratatui/crossterm) frontend entry point.
use anyhow::{ensure, Result};
use clap::Parser;
use crossterm::{
    event::{self, Event, KeyEventKind},
    execute,
    terminal::{enable_raw_mode, EnterAlternateScreen},
};
use iot_power_tui::{
    archive, client, network,
    operation::{Capture, Event as CaptureEvent, OperationKind},
    runtime::State,
    source, ui, Args, TerminalGuard,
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
    if args.handle_pending()? {
        return Ok(());
    }
    if args.list_devices {
        return source::usb::list_devices();
    }
    if args.history {
        return show_history(&args.data_dir);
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
    run_tui(&args)
}
fn show_history(path: &str) -> Result<()> {
    let root = std::path::Path::new(path);
    let sessions = root.join("sessions");
    archive::browse(vec![if sessions.is_dir() {
        sessions
    } else {
        root.to_owned()
    }])
}
fn run_tui(args: &Args) -> Result<()> {
    let guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let mut capture = Capture::new(args)?;
    let mut editor: Option<ui::ConfigEditor> = None;
    let mut settings = ui::UiState::default();
    let mut notice = None;
    let mut session_prompt: Option<ui::SessionPrompt> = None;
    loop {
        if let Some(event) = capture.poll()? {
            match event {
                CaptureEvent::Exit => break,
                CaptureEvent::Prompt(name) => session_prompt = Some(ui::SessionPrompt::new(name)),
                CaptureEvent::ConfirmExit => settings.dialog = Some(0),
                CaptureEvent::Failed(kind, message) => {
                    notice = Some(message);
                    match kind {
                        OperationKind::Reconfigure(next) => {
                            let mut edit = ui::ConfigEditor::new(next);
                            edit.error = notice.clone();
                            editor = Some(edit);
                        }
                        OperationKind::Rotate { name, .. } => {
                            let mut prompt = ui::SessionPrompt::new(name);
                            prompt.error = notice.clone();
                            session_prompt = Some(prompt);
                        }
                        _ => settings.dialog = Some(0),
                    }
                }
            }
        }
        let s = capture.shared.lock().unwrap().clone();
        let current = capture.current(&s);
        let config = capture.config;
        let snapshot = capture.progress.lock().unwrap().clone();
        let frame_deadline = Instant::now() + Duration::from_millis(100);
        terminal.draw(|f| {
            ui::render(
                f,
                ui::View {
                    state: &s,
                    totals: &current,
                    settings: &settings,
                    rate: capture.rate,
                    target: &capture.target,
                    remote: false,
                    cache: &capture.cache,
                    progress: capture.busy().then_some(&snapshot),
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
        if key.kind != KeyEventKind::Press || capture.busy() {
            continue;
        }
        if key.code == event::KeyCode::Char('h')
            && session_prompt.is_none()
            && editor.is_none()
            && settings.dialog.is_none()
        {
            archive::browse(vec![
                std::path::PathBuf::from(&capture.target).join("sessions"),
                std::path::PathBuf::from(&capture.cache)
                    .parent()
                    .unwrap()
                    .to_owned(),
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
                if choice != ui::SessionChoice::Cancel {
                    notice = None;
                    capture.begin(OperationKind::Rotate {
                        save: choice == ui::SessionChoice::Save,
                        name,
                    });
                }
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
                    capture.reset_metrics();
                    None
                }
                ui::Action::RequestExit => {
                    if capture.empty() {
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
            notice = None;
            capture.begin(kind);
        }
    }
    drop(terminal);
    drop(guard);
    if let Some(warning) = capture.warning {
        eprintln!("{warning}");
    }
    let totals = capture.total;
    println!("Capture: sessions={} received={} accepted={} staged={} saved={} missing_packets={} invalid={} dropped={} destination={}",
        totals.sessions,totals.received,totals.accepted,totals.staged,capture.saved,totals.gaps,totals.invalid,totals.dropped,if capture.saved>0{&capture.target}else{"discarded"});
    if let Some(error) = totals.error {
        anyhow::bail!("{error}")
    }
    Ok(())
}
