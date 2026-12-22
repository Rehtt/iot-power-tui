#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! GPUI (GPU) frontend entry point; built only with the "gui" feature.
use std::ffi::OsString;

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches};
use iot_power_tui::Args;

fn main() -> Result<()> {
    let mut argv: Vec<OsString> = std::env::args_os().collect();
    if argv.len() == 1 {
        // Launched without arguments (double-clicked): capture from the CC device.
        argv.push(OsString::from("--usb"));
    }
    let matches = Args::command()
        .name("iot-power-gui")
        .about("IoT Power CC USB 图形采集工具")
        .get_matches_from(argv);
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    iot_power_tui::gui::run(&args)
}
