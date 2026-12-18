//! Where Servo paints and how frames reach the plugin.
//!
//! [`FrameContext`] implements Servo's [`RenderingContext`]: it renders with ANGLE into three
//! shared D3D11 textures and publishes each presented frame through a [`FrameChannel`], a
//! small shared-memory section with a lock-free triple buffer that tells the plugin which
//! texture is newest (layout in `ToPluginMessages.fbs`). No pixel is copied.

use std::cell::{Cell, RefCell};
use std::mem::ManuallyDrop;
use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bw_ffi::angle::{AngleDevice, RenderTarget};
use bw_ffi::shm::SharedMemory;

use bw_protocol::{
    FRAME_CHANNEL_MAGIC, FRAME_FRESH, FRAME_SLOT_MASK, FRAME_SLOTS, FRAME_WORD_MAGIC, FRAME_WORD_READY, FRAME_WORD_SLOTS,
    FrameBufferMessage, Guid, RpcCall,
};
use dpi::PhysicalSize;
use gleam::gl::{self, Gl};
use servo::{DeviceIntRect, RefreshDriver, RenderingContext, RgbaImage};

use crate::ipc::Outbox;


/// Shared-memory triple buffer, the renderer ("producer") side. Slots are texture indices.
pub struct FrameChannel {
    shm: SharedMemory,
    /// Slot the renderer currently draws into.
    back: usize,
    /// Slot most recently published (never drawn into until it comes back as `back`).
    published: Option<usize>,
}

impl FrameChannel {
    pub fn create(name: &str) -> io::Result<Self> {
        let shm = SharedMemory::create(name)?;
        let words = shm.words();
        words[FRAME_WORD_SLOTS].store(FRAME_SLOTS as u32, Ordering::Relaxed);
        words[FRAME_WORD_READY].store(1, Ordering::Relaxed); // slot 1 is "ready" but not fresh
        words[FRAME_WORD_MAGIC].store(FRAME_CHANNEL_MAGIC, Ordering::Release);
        Ok(Self { shm, back: 0, published: None })
    }

    pub fn name(&self) -> &str {
        self.shm.name()
    }

    pub fn back(&self) -> usize {
        self.back
    }

    /// Hands the back slot to the plugin and takes over whichever slot it returned.
    pub fn publish(&mut self) {
        let words = self.shm.words();
        let returned = words[FRAME_WORD_READY].swap(self.back as u32 | FRAME_FRESH, Ordering::AcqRel);
        self.published = Some(self.back);
        self.back = (returned & FRAME_SLOT_MASK) as usize % FRAME_SLOTS;
    }

    pub fn published(&self) -> Option<usize> {
        self.published
    }
}

/// Servo's refresh driver, ticking at the overlay's framerate and only on demand.
pub struct FrameClock {
    interval: Cell<Duration>,
    last_tick: Cell<Instant>,
    waiting: RefCell<Vec<Box<dyn Fn() + Send + 'static>>>,
}

impl FrameClock {
    pub fn new(framerate: i32) -> Rc<Self> {
        Rc::new(Self {
            interval: Cell::new(frame_interval(framerate)),
            last_tick: Cell::new(Instant::now()),
            waiting: RefCell::default(),
        })
    }

    pub fn set_framerate(&self, framerate: i32) {
        self.interval.set(frame_interval(framerate));
    }

    pub fn interval(&self) -> Duration {
        self.interval.get()
    }

    /// When the next animation tick is due, if Servo asked for one.
    pub fn deadline(&self) -> Option<Instant> {
        (!self.waiting.borrow().is_empty()).then(|| self.last_tick.get() + self.interval.get())
    }

    /// Runs Servo's frame callbacks if their tick is due.
    pub fn tick_if_due(&self, now: Instant) {
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            self.last_tick.set(now);
            let callbacks = std::mem::take(&mut *self.waiting.borrow_mut());
            callbacks.iter().for_each(|callback| callback());
        }
    }
}

impl RefreshDriver for FrameClock {
    fn observe_next_frame(&self, start_frame_callback: Box<dyn Fn() + Send + 'static>) {
        self.waiting.borrow_mut().push(start_frame_callback);
    }
}

pub fn frame_interval(framerate: i32) -> Duration {
    Duration::from_secs_f64(1.0 / framerate.clamp(1, 300) as f64)
}

pub struct FrameContext {
    guid: Guid,
    device: Rc<AngleDevice>,
    /// One shared texture per channel slot.
    targets: RefCell<Vec<RenderTarget>>,
    gleam: Rc<dyn Gl>,
    glow: Arc<glow::Context>,
    size: Cell<PhysicalSize<u32>>,
    clock: Rc<FrameClock>,
    channel: RefCell<FrameChannel>,
    generation: Cell<u32>,
    /// Where every new channel is announced (a FrameBuffer message).
    outbox: Outbox,
    /// Bumped on every present, used to invalidate hit-test caches.
    frames: Cell<u64>,
    webgl: Option<WebGl>,
}

/// Imports the frames of Servo's WebGL thread (surfman surfaces: shared D3D11 textures) into this
/// context, as Servo's own surfman rendering contexts do.
struct WebGl {
    device: surfman::Device,
    /// A view of the context, created surfaceless: it owns nothing, and surfman's
    /// `destroy_context` would unbind the context Servo still renders with, so it is never dropped.
    context: RefCell<ManuallyDrop<surfman::Context>>,
}

impl WebGl {
    fn new(device: &AngleDevice) -> Option<Self> {
        device
            .surfman()
            .inspect_err(|error| log::warn!("WebGL unavailable: {error}"))
            .ok()
            .map(|(device, context)| Self { device, context: RefCell::new(ManuallyDrop::new(context)) })
    }

    fn import(&self, surface: surfman::Surface) -> Option<(surfman::SurfaceTexture, u32, euclid::default::Size2D<i32>)> {
        let size = self.device.surface_info(&surface).size;
        let texture = match self.device.create_surface_texture(&mut self.context.borrow_mut(), surface) {
            Ok(texture) => texture,
            Err((error, surface)) => {
                // A surfman surface must be destroyed by its owner (the WebGL thread), never dropped.
                log::warn!("cannot show a WebGL frame: {error:?}");
                std::mem::forget(surface);
                return None;
            }
        };
        let gl_texture = self.device.surface_texture_object(&texture).map_or(0, |texture| texture.0.get());
        Some((texture, gl_texture, size))
    }

    fn release(&self, texture: surfman::SurfaceTexture) -> Option<surfman::Surface> {
        match self.device.destroy_surface_texture(&mut self.context.borrow_mut(), texture) {
            Ok(surface) => Some(surface),
            Err((error, texture)) => {
                log::warn!("cannot release a WebGL frame: {error:?}");
                std::mem::forget(texture);
                None
            }
        }
    }
}

impl FrameContext {
    pub fn new(
        guid: Guid,
        device: &Rc<AngleDevice>,
        size: PhysicalSize<u32>,
        clock: Rc<FrameClock>,
        outbox: Outbox,
    ) -> Result<Rc<Self>, String> {
        let size = clamp_size(size);
        let targets = create_targets(device, size)?;
        device.make_current(&targets[0], &targets[0])?;
        let (glow, gleam) = device.load_gl();
        let generation = 0;
        let channel = create_channel(guid, generation)?;
        let context = Rc::new(Self {
            guid,
            device: device.clone(),
            targets: RefCell::new(targets),
            gleam,
            glow,
            size: Cell::new(size),
            clock,
            channel: RefCell::new(channel),
            generation: Cell::new(generation),
            outbox,
            frames: Cell::new(0),
            webgl: WebGl::new(device),
        });
        context.announce();
        Ok(context)
    }

    pub fn frames_presented(&self) -> u64 {
        self.frames.get()
    }

    /// Alpha of the last presented frame at `(x, y)` in overlay pixels, for click-through.
    pub fn alpha_at(&self, x: u32, y: u32) -> Option<u8> {
        let published = self.channel.borrow().published()?;
        self.read_alpha(Some(published), x, y)
    }

    /// Alpha of the frame just painted and not yet presented. Read right before `present`, it
    /// costs no extra GPU wait: `present` has to wait for that frame anyway.
    pub fn painted_alpha_at(&self, x: u32, y: u32) -> Option<u8> {
        let alpha = self.read_alpha(None, x, y);
        let _ = self.bind_targets();
        alpha
    }

    fn read_alpha(&self, slot: Option<usize>, x: u32, y: u32) -> Option<u8> {
        let size = self.size.get();
        if x >= size.width || y >= size.height {
            return None;
        }
        self.bind(slot).ok()?;
        self.gleam.bind_framebuffer(gl::FRAMEBUFFER, 0);
        let pixel = self.gleam.read_pixels(x as i32, (size.height - 1 - y) as i32, 1, 1, gl::RGBA, gl::UNSIGNED_BYTE);
        pixel.get(3).copied()
    }

    /// Tells the plugin about the current channel and its textures.
    fn announce(&self) {
        let size = self.size.get();
        let message = FrameBufferMessage {
            guid: self.guid.to_vec(),
            channel: self.channel.borrow().name().to_owned(),
            width: size.width as i32,
            height: size.height as i32,
            texture_handles: self.targets.borrow().iter().map(RenderTarget::shared_handle).collect(),
            flip_y: true,
        };
        self.outbox.send(RpcCall { frame_buffer: Some(Box::new(message)), ..Default::default() });
    }

    /// Makes the context current, drawing into the back slot and reading (glReadPixels) from
    /// slot `read` (default: the back slot).
    fn bind(&self, read: Option<usize>) -> Result<(), String> {
        let targets = self.targets.borrow();
        let back = self.channel.borrow().back();
        self.device.make_current(&targets[back], &targets[read.unwrap_or(back)])
    }

    /// The binding between frames: draws into the back slot, reads (hit testing) the last published one.
    fn bind_targets(&self) -> Result<(), surfman::Error> {
        self.bind(self.channel.borrow().published()).map_err(|error| {
            log::error!("{error}");
            surfman::Error::Failed
        })
    }
}

fn clamp_size(size: PhysicalSize<u32>) -> PhysicalSize<u32> {
    PhysicalSize::new(size.width.clamp(1, 16384), size.height.clamp(1, 16384))
}

fn create_targets(device: &AngleDevice, size: PhysicalSize<u32>) -> Result<Vec<RenderTarget>, String> {
    (0..FRAME_SLOTS).map(|_| device.create_target(size.width, size.height)).collect()
}

fn create_channel(guid: Guid, generation: u32) -> Result<FrameChannel, String> {
    let name = channel_name(guid, generation);
    FrameChannel::create(&name).map_err(|e| format!("frame channel {name}: {e}"))
}

/// Name of the shared-memory section (a Windows kernel object name: no backslashes).
fn channel_name(guid: Guid, generation: u32) -> String {
    format!("browsingway-{}-{guid}-{generation}", std::process::id())
}

impl RenderingContext for FrameContext {
    fn prepare_for_rendering(&self) {
        let _ = self.bind_targets();
        self.gleam.bind_framebuffer(gl::FRAMEBUFFER, 0);
    }

    fn read_to_image(&self, rect: DeviceIntRect) -> Option<RgbaImage> {
        // The trait reads the frame just rendered and not yet presented: the back texture
        // (bind_targets reads from the last *published* one, for hit testing).
        self.bind(None).ok()?;
        self.gleam.bind_framebuffer(gl::FRAMEBUFFER, 0);
        let height = self.size.get().height as i32;
        let (w, h) = (rect.width(), rect.height());
        let pixels = self.gleam.read_pixels(rect.min.x, height - rect.max.y, w, h, gl::RGBA, gl::UNSIGNED_BYTE);
        let row = w as usize * 4;
        let flipped: Vec<u8> = pixels.chunks_exact(row).rev().flatten().copied().collect();
        let _ = self.bind_targets();
        RgbaImage::from_raw(w as u32, h as u32, flipped)
    }

    fn size(&self) -> PhysicalSize<u32> {
        self.size.get()
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        let size = clamp_size(size);
        if size == self.size.get() {
            return;
        }
        // Create both before switching, so a failure keeps the old, still announced frames.
        let generation = self.generation.get() + 1;
        let created = create_targets(&self.device, size).and_then(|targets| Ok((targets, create_channel(self.guid, generation)?)));
        match created {
            Ok((targets, channel)) => {
                *self.targets.borrow_mut() = targets;
                *self.channel.borrow_mut() = channel;
                self.size.set(size);
                self.generation.set(generation);
                self.announce();
            }
            Err(error) => log::error!("resize to {size:?} failed: {error}"),
        }
        let _ = self.bind_targets();
    }

    fn present(&self) {
        // The plugin samples the texture from another device: make sure the GPU has finished
        // before handing it over.
        self.gleam.finish();
        self.channel.borrow_mut().publish();
        let _ = self.bind_targets();
        self.frames.set(self.frames.get() + 1);
    }

    fn make_current(&self) -> Result<(), surfman::Error> {
        self.bind_targets()
    }

    fn gleam_gl_api(&self) -> Rc<dyn Gl> {
        self.gleam.clone()
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.glow.clone()
    }

    fn create_texture(&self, surface: surfman::Surface) -> Option<(surfman::SurfaceTexture, u32, euclid::default::Size2D<i32>)> {
        self.webgl.as_ref()?.import(surface)
    }

    fn destroy_texture(&self, texture: surfman::SurfaceTexture) -> Option<surfman::Surface> {
        self.webgl.as_ref()?.release(texture)
    }

    /// Enables WebGL: Servo's WebGL thread creates its surfman device from this connection.
    fn connection(&self) -> Option<surfman::Connection> {
        self.webgl.as_ref().map(|webgl| webgl.device.connection())
    }

    fn refresh_driver(&self) -> Option<Rc<dyn RefreshDriver>> {
        Some(self.clock.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triple_buffer_never_hands_out_the_consumers_slot() {
        let name = format!("bw-frame-test-{}", std::process::id()); // kernel object names have no backslashes
        let mut producer = FrameChannel::create(&name).unwrap();
        let consumer = SharedMemory::open(&name).unwrap();
        assert_eq!(consumer.words()[FRAME_WORD_MAGIC].load(Ordering::Acquire), FRAME_CHANNEL_MAGIC);
        let mut front = 2;
        assert!(!bw_testing::take_fresh_slot(&consumer.words()[FRAME_WORD_READY], &mut front));
        for frame in 0..50 {
            assert_ne!(producer.back(), front, "producer must never draw into the displayed slot");
            let drawn = producer.back();
            producer.publish();
            if frame % 3 != 0 {
                assert!(bw_testing::take_fresh_slot(&consumer.words()[FRAME_WORD_READY], &mut front));
                assert_eq!(front, drawn, "consumer sees the latest frame");
            }
            let mut slots = [producer.back(), front, (consumer.words()[FRAME_WORD_READY].load(Ordering::Acquire) & FRAME_SLOT_MASK) as usize];
            slots.sort();
            assert_eq!(slots, [0, 1, 2]);
        }
    }

    #[test]
    fn frame_clock_only_ticks_when_asked() {
        let clock = FrameClock::new(10);
        assert!(clock.deadline().is_none());
        let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = fired.clone();
        clock.observe_next_frame(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        let deadline = clock.deadline().unwrap();
        clock.tick_if_due(deadline - Duration::from_millis(1));
        assert_eq!(fired.load(Ordering::SeqCst), 0);
        clock.tick_if_due(deadline);
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert!(clock.deadline().is_none());
        assert_eq!(frame_interval(1000), Duration::from_secs_f64(1.0 / 300.0));
    }
}
