//! The Browsingway IPC protocol.
//!
//! Message types are generated at build time by planus from
//! `Browsingway.Common/FlatBuffers/*.fbs` (see `build.rs`). This module adds the pipe
//! framing (`u32` little-endian length + FlatBuffer of an [`RpcCall`]) and small helpers.
#![deny(unsafe_code)]

use std::fmt;
use std::io::{self, Read, Write};

#[allow(unsafe_code, clippy::all, dead_code, unused_imports, unexpected_cfgs, non_snake_case, missing_docs)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/ipc_generated.rs"));
}

pub use generated::browsingway::common::ipc::*;
pub use planus::ReadAsRoot;

/// Upper bound for one message; anything bigger is treated as a corrupt stream.
pub const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// Magic value at the start of a frame channel (see `ToPluginMessages.fbs`).
pub const FRAME_CHANNEL_MAGIC: u32 = 0x3146_5742;
/// Size of a frame channel (the header; the frames themselves are shared textures).
pub const FRAME_CHANNEL_HEADER_SIZE: usize = 64;
/// Number of buffers in a frame channel (triple buffering).
pub const FRAME_SLOTS: usize = 3;
/// "fresh" bit of the ready word.
pub const FRAME_FRESH: u32 = 0x100;

/// Serializes one call into a standalone FlatBuffer.
pub fn encode(call: &RpcCall) -> Vec<u8> {
    let mut builder = planus::Builder::new();
    builder.finish(call, None).to_vec()
}

/// Parses one FlatBuffer produced by [`encode`] (or by FlatSharp on the plugin side).
pub fn decode(bytes: &[u8]) -> io::Result<RpcCall> {
    let root = RpcCallRef::read_as_root(bytes).map_err(invalid)?;
    RpcCall::try_from(root).map_err(invalid)
}

/// Writes one length-prefixed message and flushes it.
pub fn write_message(writer: &mut impl Write, call: &RpcCall) -> io::Result<()> {
    let bytes = encode(call);
    let mut frame = Vec::with_capacity(bytes.len() + 4);
    frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    frame.extend_from_slice(&bytes);
    // One write call per message keeps messages atomic on message-mode pipes too.
    writer.write_all(&frame)?;
    writer.flush()
}

/// Reads one length-prefixed message. `Ok(None)` means the other side closed the pipe.
pub fn read_message(reader: &mut impl Read) -> io::Result<Option<RpcCall>> {
    let mut len = [0u8; 4];
    match reader.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if is_disconnect(&e) => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MESSAGE_SIZE {
        return Err(invalid(format!("message of {len} bytes exceeds the limit")));
    }
    let mut bytes = vec![0u8; len];
    match reader.read_exact(&mut bytes) {
        Ok(()) => decode(&bytes).map(Some),
        Err(e) if is_disconnect(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// End of stream or a broken pipe (Windows reports a closed pipe as `BrokenPipe`).
pub fn is_disconnect(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe)
}

fn invalid(error: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

impl RenderParams {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut builder = planus::Builder::new();
        builder.finish(self, None).to_vec()
    }

    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let root = RenderParamsRef::read_as_root(bytes).map_err(invalid)?;
        RenderParams::try_from(root).map_err(invalid)
    }
}

/// The pipes of `RenderParams.IpcChannelName`, as the plugin creates them (IpcBase.cs):
/// (to the renderer, to the plugin).
pub fn pipe_paths(ipc_channel_name: &str) -> (String, String) {
    (format!(r"\\.\pipe\{ipc_channel_name}-in"), format!(r"\\.\pipe\{ipc_channel_name}-out"))
}

/// A .NET `System.Guid` in its `ToByteArray()` layout.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Guid(pub [u8; 16]);

impl Guid {
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Guid)
    }

    pub fn to_vec(self) -> Vec<u8> {
        self.0.to_vec()
    }
}

impl fmt::Display for Guid {
    /// Same text as .NET's `Guid.ToString()` (the first three groups are little-endian).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u16::from_le_bytes([b[4], b[5]]),
            u16::from_le_bytes([b[6], b[7]]),
            b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
        )
    }
}

impl fmt::Debug for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Bit values of the `MouseButton` enum, used as masks on the wire.
pub mod mouse_mask {
    pub const PRIMARY: u32 = super::MouseButton::Primary as u32;
    pub const SECONDARY: u32 = super::MouseButton::Secondary as u32;
    pub const TERTIARY: u32 = super::MouseButton::Tertiary as u32;
    pub const FOURTH: u32 = super::MouseButton::Fourth as u32;
    pub const FIFTH: u32 = super::MouseButton::Fifth as u32;
}

/// Bit values of the `InputModifier` enum, used as a mask on the wire.
pub mod modifier_mask {
    pub const SHIFT: u8 = super::InputModifier::Shift as u8;
    pub const CONTROL: u8 = super::InputModifier::Control as u8;
    pub const ALT: u8 = super::InputModifier::Alt as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guid() -> Guid {
        Guid([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16])
    }

    #[test]
    fn guid_formats_like_dotnet() {
        assert_eq!(guid().to_string(), "04030201-0605-0807-090a-0b0c0d0e0f10");
    }

    #[test]
    fn framed_round_trip() {
        let call = RpcCall {
            mouse_button: Some(Box::new(MouseButtonMessage {
                guid: guid().to_vec(),
                double: 0,
                down: mouse_mask::PRIMARY | mouse_mask::SECONDARY,
                leaving: false,
                modifier: modifier_mask::SHIFT,
                up: 0,
                wheel_x: 0.0,
                wheel_y: -1.0,
                x: 10.5,
                y: 20.0,
            })),
            ..Default::default()
        };
        let mut pipe = Vec::new();
        write_message(&mut pipe, &call).unwrap();
        write_message(&mut pipe, &RpcCall::default()).unwrap();
        let mut reader = pipe.as_slice();
        assert_eq!(read_message(&mut reader).unwrap().unwrap(), call);
        assert_eq!(read_message(&mut reader).unwrap().unwrap(), RpcCall::default());
        assert!(read_message(&mut reader).unwrap().is_none());
    }

    #[test]
    fn truncated_stream_is_a_disconnect() {
        let mut pipe = Vec::new();
        write_message(&mut pipe, &RpcCall::default()).unwrap();
        pipe.truncate(pipe.len() - 1);
        assert!(read_message(&mut pipe.as_slice()).unwrap().is_none());
    }

    #[test]
    fn oversized_length_is_rejected() {
        let pipe = (u32::MAX).to_le_bytes();
        assert!(read_message(&mut pipe.as_slice()).is_err());
    }

    #[test]
    fn render_params_round_trip() {
        let params = RenderParams {
            cef_assembly_dir: String::new(),
            cef_cache_dir: String::new(),
            dalamud_assembly_dir: String::new(),
            dxgi_adapter_luid_high: 1,
            dxgi_adapter_luid_low: 2,
            ipc_channel_name: "bw-1".into(),
            keep_alive_handle_name: String::new(),
            parent_pid: 42,
            guid: guid().to_vec(),
            storage_dir: "C:\\x".into(),
            dev_tools: true,
        };
        assert_eq!(RenderParams::from_bytes(&params.to_bytes()).unwrap(), params);
    }
}
