//! The two pipes to the plugin.
//!
//! The plugin creates both pipe servers before starting the renderer; the renderer opens
//! them as plain files (`\\.\pipe\...`), so no unsafe code is needed. One pipe per direction
//! avoids the Windows rule that synchronous I/O on a single handle is serialised (a blocked
//! read would otherwise block every write).
//!
//! When the plugin (or the game) goes away the read end reports end-of-file/broken pipe,
//! which is how the renderer notices that it should exit: no parent-process polling.

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter};
use std::sync::mpsc::{self, Sender};
use std::thread;

use bw_protocol::RpcCall;

use crate::app::Event;

/// Sends messages to the plugin from any thread, without blocking the caller.
#[derive(Clone)]
pub struct Outbox(Sender<RpcCall>);

impl Outbox {
    pub fn send(&self, call: RpcCall) {
        let _ = self.0.send(call);
    }
}

/// Opens both pipes and starts the reader and writer threads.
pub fn connect(to_renderer: &str, to_plugin: &str, events: Sender<Event>) -> io::Result<Outbox> {
    // Same order as the plugin, which accepts "to renderer" first, then "to plugin".
    let reader = File::open(to_renderer)?;
    let writer = OpenOptions::new().write(true).open(to_plugin)?;

    thread::Builder::new().name("ipc-read".into()).spawn(move || {
        let mut reader = BufReader::new(reader);
        loop {
            match bw_protocol::read_message(&mut reader) {
                Ok(Some(call)) => {
                    if events.send(Event::Message(Box::new(call))).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    log::error!("reading from plugin: {error}");
                    break;
                }
            }
        }
        let _ = events.send(Event::Disconnected);
    })?;

    let (tx, rx) = mpsc::channel::<RpcCall>();
    thread::Builder::new().name("ipc-write".into()).spawn(move || {
        let mut writer = BufWriter::new(writer);
        for call in rx {
            if let Err(error) = bw_protocol::write_message(&mut writer, &call) {
                if !bw_protocol::is_disconnect(&error) {
                    log::error!("writing to plugin: {error}");
                }
                break;
            }
        }
    })?;
    Ok(Outbox(tx))
}
