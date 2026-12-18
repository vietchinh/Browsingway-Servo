//! Browsingway renderer: hosts one browser overlay with Servo and streams its frames to the
//! Browsingway Dalamud plugin. See the README for the architecture.
//!
//! Usage: `browsingway-renderer <base64 RenderParams FlatBuffer>` (started by the plugin).
#![deny(unsafe_code)]
// Windows GUI subsystem: no console window pops up; stdout/stderr are still inherited
// when the plugin redirects them.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod audio;
mod controls;
mod frame;
mod input;
mod ipc;

use std::io::Write;
use std::process::ExitCode;

use base64::Engine;
use bw_protocol::RenderParams;

fn main() -> ExitCode {
    init_logging();
    let Some(arg) = std::env::args().nth(1) else {
        eprintln!("usage: browsingway-renderer <base64 RenderParams>");
        return ExitCode::from(2);
    };
    let params = match base64::engine::general_purpose::STANDARD
        .decode(arg.trim())
        .map_err(|e| e.to_string())
        .and_then(|bytes| RenderParams::from_bytes(&bytes).map_err(|e| e.to_string()))
    {
        Ok(params) => params,
        Err(error) => {
            log::error!("invalid RenderParams argument: {error}");
            return ExitCode::from(2);
        }
    };
    match app::run(params) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log::error!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Logs to stderr as `LEVEL target: message`; the plugin forwards the lines to its log.
/// Filter with `BROWSINGWAY_LOG` (env_logger syntax), default `warn,browsingway_renderer=info,bw_ffi=info`.
fn init_logging() {
    let filter = std::env::var("BROWSINGWAY_LOG")
        .unwrap_or_else(|_| "warn,browsingway_renderer=info,bw_ffi=info".to_owned());
    env_logger::Builder::new()
        .parse_filters(&filter)
        .format(|out, record| writeln!(out, "{} {}: {}", record.level(), record.target(), record.args()))
        .target(env_logger::Target::Stderr)
        .init();
}
