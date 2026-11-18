#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! GPUI (GPU) frontend entry point; built only with the "gui" feature.
use std::ffi::OsString;

use anyhow::Result;
use clap::Parser;
use iot_power_tui::Args;

fn main() -> Result<()> {
    let mut argv: Vec<OsString> = std::env::args_os().collect();
    if argv.len() == 1 {
        // Launched without arguments (double-clicked): capture from the CC device.
        argv.push(OsString::from("--usb"));
    }
    let args = Args::parse_from(argv);
    iot_power_tui::gui::run(&args)
}
