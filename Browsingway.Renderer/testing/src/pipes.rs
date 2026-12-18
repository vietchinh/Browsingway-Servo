//! The two named pipes, plugin side (`RenderProcess.cs`). The renderer opens them as plain files.

use std::fs::File;
use std::io;
use std::os::windows::io::OwnedHandle;

use interprocess::os::windows::named_pipe::{PipeListener, PipeListenerOptions, pipe_mode};

/// Both pipes, created but not yet opened by the renderer. Pass `to_renderer`/`to_plugin` in
/// `RenderParams`, start the renderer, then `accept`.
pub struct PipeServers {
    pub to_renderer: String,
    pub to_plugin: String,
    outbound: PipeListener<pipe_mode::None, pipe_mode::Bytes>,
    inbound: PipeListener<pipe_mode::Bytes, pipe_mode::None>,
}

impl PipeServers {
    /// Creates the pipes; `tag` makes the names unique.
    pub fn create(tag: &str) -> io::Result<Self> {
        let to_renderer = format!(r"\\.\pipe\bw-{tag}-in");
        let to_plugin = format!(r"\\.\pipe\bw-{tag}-out");
        let outbound = PipeListenerOptions::new().path(to_renderer.as_str()).create_send_only::<pipe_mode::Bytes>()?;
        let inbound = PipeListenerOptions::new().path(to_plugin.as_str()).create_recv_only::<pipe_mode::Bytes>()?;
        Ok(PipeServers { to_renderer, to_plugin, outbound, inbound })
    }

    /// Waits until the renderer opened both pipes ("to renderer" first, like the renderer) and
    /// returns (writer to the renderer, reader from the renderer). Blocks without a timeout, so
    /// callers that must survive a dead renderer run it on a thread.
    pub fn accept(self) -> io::Result<(File, File)> {
        // The tests read and write the pipes as plain files, like the renderer does.
        let writer = OwnedHandle::try_from(self.outbound.accept()?).map_err(|_| io::Error::other("pipe handle in use"))?;
        let reader = OwnedHandle::try_from(self.inbound.accept()?).map_err(|_| io::Error::other("pipe handle in use"))?;
        Ok((File::from(writer), File::from(reader)))
    }
}
