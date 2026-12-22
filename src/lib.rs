//! IoT Power CC capture library shared by the terminal (TUI) and GPUI frontends.
//!
//! Everything below is frontend independent; module ui holds the ratatui frontend,
//! module viewmodel the data both frontends render, and module gui (feature "gui")
//! the GPUI frontend.
pub mod archive;
pub mod client;
pub mod domain;
pub mod history;
pub mod network;
pub mod operation;
pub mod protocol;
pub mod recording;
pub mod runtime;
pub mod source;
pub mod storage;
pub mod ui;
pub mod viewmodel;
pub mod workspace;

#[cfg(feature = "gui")]
pub mod gui;

use anyhow::Result;
use clap::{ArgGroup, Parser};
use crossterm::{
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::io::stdout;

#[derive(Parser, Debug, Clone)]
#[command(version)]
#[command(name="iot-power-tui",about="IoT Power CC USB 终端采集工具",group(ArgGroup::new("source").args(["usb","mock","replay","port","list_devices"]).required(false)))]
#[command(group(ArgGroup::new("input_or_mode").args(["usb", "mock", "replay", "port", "list_devices", "service", "client", "history","recover","discard_pending","pending"]).required(true).multiple(true)))]
#[command(group(ArgGroup::new("remote").args(["service", "client"])))]
#[command(group(ArgGroup::new("usb_mode").args(["usb", "service"]).multiple(true)))]
pub struct Args {
    #[arg(long)]
    pub usb: bool,
    #[arg(long, conflicts_with_all=["client","list_devices"])]
    pub service: bool,
    #[arg(long, conflicts_with_all=["usb","mock","replay","port","device","list_devices","data_dir","baud"])]
    pub client: bool,
    #[arg(long, conflicts_with_all=["usb","mock","replay","port","service","client","list_devices","device"])]
    pub history: bool,
    #[arg(long, requires = "remote")]
    pub addr: Option<std::net::SocketAddr>,
    #[arg(long, requires = "client", conflicts_with_all=["source","service","device"], default_value = "./downloads")]
    pub download_dir: String,
    #[arg(long,requires="usb_mode",conflicts_with_all=["mock","replay","port","list_devices"])]
    pub device: Option<String>,
    #[arg(long)]
    pub list_devices: bool,
    /// Serial JSONL input, not the native CC USB protocol.
    #[arg(long)]
    pub port: Option<String>,
    #[arg(long, default_value_t = 115200)]
    pub baud: u32,
    #[arg(long)]
    pub mock: bool,
    #[arg(long)]
    pub replay: Option<String>,
    /// List idle capture groups left by previous runs.
    #[arg(long,conflicts_with_all=["source","remote","history","recover","discard_pending"])]
    pub pending: bool,
    /// Publish the committed segments of a pending capture UUID.
    #[arg(long, conflicts_with_all=["source","remote","history","discard_pending"])]
    pub recover: Option<uuid::Uuid>,
    /// Permanently discard the pending capture UUID.
    #[arg(long, conflicts_with_all=["source","remote","history"])]
    pub discard_pending: Option<uuid::Uuid>,
    #[arg(long = "data-dir", value_name = "DIR", default_value = "./data")]
    pub data_dir: String,
    /// Bytes per recording buffer (two buffers); M is decimal, MiB is binary.
    #[arg(long, default_value="10M",value_parser=recording::parse_size,conflicts_with_all=["client","list_devices"])]
    pub buffer_size: usize,
    /// Software recording rate in Hz; CC acquisition remains 10000 Hz.
    #[arg(long,default_value_t=10000,conflicts_with_all=["client","list_devices"])]
    pub sample_rate: u32,
}
impl Args {
    pub fn handle_pending(&self) -> Result<bool> {
        let root = std::path::Path::new(&self.data_dir);
        if let Some(id) = self.recover.or(self.discard_pending) {
            workspace::resolve_pending(root, id, self.recover.is_some())?;
            return Ok(true);
        }
        if !self.client && !self.list_devices && !self.history {
            for id in workspace::pending(root)? {
                if self.pending {
                    println!("{id}");
                    continue;
                }
                eprintln!(
                    "发现暂存会话 {id}，使用 --recover {id} 保存或 --discard-pending {id} 丢弃"
                );
            }
        }
        Ok(self.pending)
    }
    pub fn config(&self) -> recording::Config {
        recording::Config {
            buffer_size_bytes: self.buffer_size,
            sample_rate_hz: self.sample_rate,
        }
    }

    pub fn source(&self) -> Box<dyn source::DataSource> {
        if self.usb || (self.service && !self.mock && self.replay.is_none() && self.port.is_none())
        {
            Box::new(source::usb::UsbSource {
                serial: self.device.clone(),
            })
        } else if self.mock {
            Box::new(source::mock::MockSource)
        } else if let Some(path) = &self.replay {
            Box::new(source::replay::ReplaySource { path: path.clone() })
        } else {
            Box::new(source::serial::SerialSource {
                port: self.port.clone().expect("validated CLI source"),
                baud: self.baud,
            })
        }
    }
}

pub struct TerminalGuard;
impl TerminalGuard {
    pub fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(stdout(), EnterAlternateScreen)?;
        Ok(guard)
    }
}
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recording_cli_defaults_units_and_invalid_rates() {
        let default = Args::try_parse_from(["app", "--usb"]).unwrap();
        assert_eq!(default.config(), recording::Config::default());
        let changed = Args::try_parse_from([
            "app",
            "--service",
            "--buffer-size",
            "10MiB",
            "--sample-rate",
            "333",
        ])
        .unwrap();
        assert_eq!(
            changed.config().validate().unwrap(),
            recording::Config {
                buffer_size_bytes: 10_485_760,
                sample_rate_hz: 333
            }
        );
        for rate in ["0", "10001"] {
            assert!(
                Args::try_parse_from(["app", "--usb", "--sample-rate", rate])
                    .unwrap()
                    .config()
                    .validate()
                    .is_err()
            );
        }
        assert!(Args::try_parse_from(["app", "--client", "--sample-rate", "333"]).is_err());
    }
    #[test]
    fn service_client_cli_modes_and_conflicts() {
        for arguments in [
            vec!["app", "--service"],
            vec!["app", "--service", "--device", "CC"],
            vec!["app", "--service", "--mock"],
            vec!["app", "--client", "--addr", "127.0.0.1:8080"],
            vec!["app", "--client", "--download-dir", "downloads"],
        ] {
            assert!(Args::try_parse_from(arguments).is_ok());
        }
        for arguments in [
            vec!["app", "--service", "--client"],
            vec!["app", "--client", "--data-dir", "capture"],
            vec!["app", "--client", "--mock"],
            vec!["app", "--mock", "--download-dir", "downloads"],
            vec!["app", "--service", "--list-devices"],
        ] {
            assert!(Args::try_parse_from(&arguments).is_err(), "{arguments:?}");
        }
    }
    #[test]
    fn requires_one_explicit_source_and_usb_for_device_selector() {
        assert!(Args::try_parse_from(["app", "--service"]).is_ok());
        assert!(Args::try_parse_from(["app", "--usb", "--mock"]).is_err());
        assert!(Args::try_parse_from(["app", "--mock", "--device", "CC"]).is_err());
        assert!(Args::try_parse_from(["app", "--usb", "--device", "CC"]).is_ok());
        assert!(Args::try_parse_from(["app", "--list-devices"]).is_ok());
    }
}
