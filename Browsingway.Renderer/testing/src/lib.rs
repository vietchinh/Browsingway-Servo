//! The plugin's side of the renderer, for the renderer's tests (the real plugin is C#):
//!
//! * [`PipeServers`]: the two named pipes (`RenderProcess.cs`);
//! * [`take_fresh_slot`]: the frame channel's ready word (`FrameSource.TryTakeFresh`);
//! * [`SharedTextureReader`]: the frame textures, read back to the CPU (the plugin draws them).
//!
//! The end-to-end tests in `tests/` drive a real renderer: set `BW_RENDERER_EXE` to one with its
//! DLLs next to it, e.g. the plugin's `out/renderer` after a build.
#![cfg(windows)]

mod pipes;
mod texture;

use std::sync::atomic::{AtomicU32, Ordering};

use bw_protocol::{FRAME_FRESH, FRAME_SLOT_MASK};

pub use pipes::PipeServers;
pub use texture::SharedTextureReader;

/// If the renderer published a new slot, swaps `front` (the slot the consumer was showing) back
/// to it and makes the published slot the new `front`. Returns whether a new frame was taken.
pub fn take_fresh_slot(ready: &AtomicU32, front: &mut usize) -> bool {
    if ready.load(Ordering::Acquire) & FRAME_FRESH == 0 {
        return false;
    }
    *front = (ready.swap(*front as u32, Ordering::AcqRel) & FRAME_SLOT_MASK) as usize;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_fresh_slot_swaps_only_published_slots() {
        let ready = AtomicU32::new(1); // slot 1 belongs to the producer side, nothing fresh
        let mut front = 2;
        assert!(!take_fresh_slot(&ready, &mut front));
        assert_eq!(front, 2);

        let published_slot = 0;
        ready.store(published_slot | FRAME_FRESH, Ordering::Release);
        assert!(take_fresh_slot(&ready, &mut front));
        assert_eq!(front, published_slot as usize);
        assert_eq!(ready.load(Ordering::Acquire), 2, "old front returned, fresh bit cleared");
        assert!(!take_fresh_slot(&ready, &mut front), "the same frame is not taken twice");
    }
}
