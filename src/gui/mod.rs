//! GPUI (GPU) frontend: local capture dashboard, built only with the "gui" feature.
use std::sync::{Arc, Mutex};

use anyhow::{bail, ensure, Result};
use gpui::{px, size, App, AppContext, Application, Bounds, WindowBounds, WindowOptions};

use crate::{operation::Capture, source, Args};

pub mod chart;
pub mod dashboard;

pub use dashboard::{Dashboard, Summary};

/// Runs the GPUI dashboard. Terminal-only modes are rejected with a hint.
pub fn run(args: &Args) -> Result<()> {
    let result = run_inner(args);
    if let Err(error) = &result {
        log_line(&args.data_dir, &format!("错误：{error:#}"));
    }
    result
}

fn run_inner(args: &Args) -> Result<()> {
    if args.handle_pending()? {
        return Ok(());
    }
    if args.list_devices {
        return source::usb::list_devices();
    }
    if args.service {
        return crate::network::run(args);
    }
    if args.client || args.history {
        bail!("图形版本暂不支持 --client / --history，请使用 TUI 版本 iot-power-tui");
    }
    args.config().validate()?;
    ensure!(
        args.usb || args.mock || args.replay.is_some() || args.port.is_some(),
        "choose --usb, --mock, --replay or --port"
    );
    let capture = Capture::new(args)?;
    let target = capture.target.clone();
    let summary = Arc::new(Mutex::new(None::<Summary>));
    let handle = summary.clone();
    let log_target = target.clone();

    // Release builds have no console: record panics so a silent exit is diagnosable.
    {
        let hook_target = target.clone();
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            log_line(&hook_target, &format!("panic: {info}"));
            default_hook(info);
        }));
    }

    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1100.0), px(720.0)), cx);
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |_, cx| cx.new(|cx| Dashboard::new(capture, handle, cx)),
        );
        match window {
            Ok(_) => cx.activate(true),
            Err(error) => log_line(&log_target, &format!("创建窗口失败：{error:#}")),
        }
    });

    let summary = summary.lock().unwrap().take();
    if let Some(summary) = summary {
        let line = format!(
            "Capture: sessions={} received={} accepted={} staged={} saved={} missing_packets={} invalid={} dropped={} destination={}",
            summary.totals.sessions,
            summary.totals.received,
            summary.totals.accepted,
            summary.totals.staged,
            summary.saved,
            summary.totals.gaps,
            summary.totals.invalid,
            summary.totals.dropped,
            if summary.saved>0 {
                summary.target.as_str()
            } else {
                "discarded"
            }
        );
        log_line(&summary.target, &line);
        write_stdout(&line);
        if let Some(warning) = summary.warning {
            log_line(&summary.target, &warning);
            write_stderr(&warning);
        }
        ensure!(
            summary.error.is_none(),
            "{}",
            summary.error.unwrap_or_default()
        );
    }
    Ok(())
}

/// Appends a timestamped line to iot-power-gui.log next to the target database.
fn log_line(target: &str, line: &str) {
    use std::io::Write;
    let path = std::path::Path::new(target).join("iot-power-gui.log");
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let existing = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        // Start with a BOM so Windows tools that assume the ANSI code page
        // (PowerShell 5.1, cmd type) still show the Chinese text correctly.
        if existing == 0 {
            let _ = file.write_all(&[0xEF, 0xBB, 0xBF]);
        }
        let _ = writeln!(
            file,
            "{} {}",
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%:z"),
            line
        );
    }
}

/// Release builds run without a console, so stdout errors must not panic.
fn write_stdout(line: &str) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn write_stderr(line: &str) {
    use std::io::Write;
    let mut err = std::io::stderr();
    let _ = writeln!(err, "{line}");
    let _ = err.flush();
}
