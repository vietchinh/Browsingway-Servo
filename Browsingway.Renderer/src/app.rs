//! The renderer's event loop: one Servo instance, one overlay (WebView).
//!
//! Everything happens on the main thread, which sleeps in `recv`/`recv_timeout` until
//! something happens: a message from the plugin, a wake-up from Servo, the end of a sound,
//! or the next deadline (an animation tick or a framerate-limited paint). Nothing polls.
//!
//! Servo calls the [`Delegate`] while `spin_event_loop` runs; the delegate only queues
//! [`PageEvent`]s, which the loop handles afterwards, so no Servo call is ever re-entered.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use bw_protocol::{
    Cursor as BwCursor, DevToolsMessage, Guid, MouseButtonMessage, NewOverlayMessage,
    RendererReadyMessage, RenderParams, RpcCall, SetCursorMessage,
};
use dpi::PhysicalSize;
use euclid::Scale;
use servo::{
    AllowOrDenyRequest, ConsoleLogLevel, Cursor, DevicePoint, EmbedderControl, EmbedderControlId, EventLoopWaker,
    InputEvent, LoadStatus, MouseButtonAction, MouseButtonEvent, MouseLeftViewportEvent, MouseMoveEvent, Opts,
    PermissionRequest, Preferences, RenderingContext, Servo, ServoBuilder, ServoDelegate, ServoError, UserContentManager, UserScript,
    WebView, WebViewBuilder, WebViewDelegate, WebViewPoint, WheelDelta, WheelEvent, WheelMode,
};
use bw_ffi::angle::AngleDevice;
use url::Url;

use crate::audio::{self, Audio};
use crate::controls::Controls;
use crate::frame::{FrameClock, FrameContext};
use crate::input::{self, KeyTranslator};
use crate::ipc::{self, Outbox};

/// Everything that can wake the main thread.
pub enum Event {
    Message(Box<RpcCall>),
    Disconnected,
    /// Servo has work to do (`EventLoopWaker`).
    Wake,
    /// A non-looping sound finished (element id, token of the play that started it).
    AudioEnded { id: String, token: u32 },
}

/// What Servo told the delegate, handled after `spin_event_loop` returns.
enum PageEvent {
    NewFrame,
    Cursor,
    LoadStatus(LoadStatus),
    ShowControl(Box<EmbedderControl>),
    HideControl(EmbedderControlId),
    Console(ConsoleLogLevel, String),
    Crashed(String),
    DevTools(u16),
}

#[derive(Clone)]
struct Waker(Sender<Event>);

impl EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        let _ = self.0.send(Event::Wake);
    }
}

#[derive(Default)]
struct Delegate {
    events: RefCell<Vec<PageEvent>>,
}

impl Delegate {
    fn push(&self, event: PageEvent) {
        self.events.borrow_mut().push(event);
    }
}

impl WebViewDelegate for Delegate {
    fn notify_new_frame_ready(&self, _: WebView) {
        self.push(PageEvent::NewFrame);
    }

    fn notify_cursor_changed(&self, _: WebView, _cursor: Cursor) {
        self.push(PageEvent::Cursor);
    }

    fn notify_load_status_changed(&self, _: WebView, status: LoadStatus) {
        self.push(PageEvent::LoadStatus(status));
    }

    fn notify_crashed(&self, _: WebView, reason: String, _backtrace: Option<String>) {
        self.push(PageEvent::Crashed(reason));
    }

    fn show_embedder_control(&self, _: WebView, control: EmbedderControl) {
        self.push(PageEvent::ShowControl(Box::new(control)));
    }

    fn hide_embedder_control(&self, _: WebView, control_id: EmbedderControlId) {
        self.push(PageEvent::HideControl(control_id));
    }

    fn show_console_message(&self, _: WebView, level: ConsoleLogLevel, message: String) {
        self.push(PageEvent::Console(level, message));
    }

    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        request.deny();
    }
}

impl ServoDelegate for Delegate {
    fn notify_error(&self, error: ServoError) {
        log::error!("Servo error: {error:?}");
    }

    fn notify_devtools_server_started(&self, port: u16, _token: String) {
        self.push(PageEvent::DevTools(port));
    }

    fn request_devtools_connection(&self, request: AllowOrDenyRequest) {
        // The server only runs when the user pressed "Open Dev Tools" and it listens on
        // 127.0.0.1 only.
        request.allow();
    }
}

struct Overlay {
    webview: WebView,
    frame: Rc<FrameContext>,
    clock: Rc<FrameClock>,
    keys: KeyTranslator,
    css: String,
    visible: bool,
    needs_paint: bool,
    last_paint: Option<Instant>,
    /// Mouse position over the overlay, in overlay pixels.
    mouse: Option<(f32, f32)>,
    reported_cursor: Option<BwCursor>,
    /// (position, frame) the transparency below the mouse was last computed for.
    hit_test: Option<((u32, u32), u64, bool)>,
}

impl Overlay {
    /// When the pending paint may happen (`now` if it is not rate limited).
    fn paint_deadline(&self, now: Instant) -> Option<Instant> {
        if !self.visible || !self.needs_paint {
            return None;
        }
        Some(self.last_paint.map_or(now, |last| last + self.clock.interval()))
    }

    fn deadline(&self, now: Instant) -> Option<Instant> {
        let tick = self.visible.then(|| self.clock.deadline()).flatten();
        [tick, self.paint_deadline(now)].into_iter().flatten().min()
    }

    fn apply_css(&self) {
        let css = serde_json::to_string(&self.css).unwrap_or_else(|_| "\"\"".into());
        let script = format!(
            "(() => {{ let s = document.getElementById('browsingway-user-css'); \
             if (!s) {{ s = document.createElement('style'); s.id = 'browsingway-user-css'; \
             (document.head || document.documentElement).append(s); }} s.textContent = {css}; }})()"
        );
        self.webview.evaluate_javascript(script, |_| {});
    }
}

struct App {
    guid: Guid,
    servo: Servo,
    delegate: Rc<Delegate>,
    outbox: Outbox,
    /// D3D11 + ANGLE on the game's adapter; every frame is a shared texture.
    device: Rc<AngleDevice>,
    audio: Audio,
    controls: Controls,
    overlay: Option<Overlay>,
    devtools_port: Option<u16>,
    exit: Option<Result<(), String>>,
}

/// Element.animate() for overlays until Servo has the Web Animations API (see the file).
const ANIMATE_SHIM: &str = include_str!("animate_shim.js");

/// How long Servo may take to shut down (and save cookies) before the process exits anyway.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

pub fn run(params: RenderParams) -> Result<(), String> {
    let guid = Guid::from_slice(&params.guid).ok_or("RenderParams.Guid must be 16 bytes")?;

    let (events, receiver) = mpsc::channel();
    let (to_renderer, to_plugin) = bw_protocol::pipe_paths(&params.ipc_channel_name);
    let outbox = ipc::connect(&to_renderer, &to_plugin, events.clone())
        .map_err(|e| format!("cannot open the plugin pipes: {e}"))?;

    // Held until the process exits: Servo keeps its profile (cookies, caches) in this directory.
    let _storage = lock_storage(Path::new(&params.storage_dir))?;

    let luid = (params.dxgi_adapter_luid_high != 0 || params.dxgi_adapter_luid_low != 0)
        .then_some((params.dxgi_adapter_luid_high, params.dxgi_adapter_luid_low));
    let device = Rc::new(AngleDevice::new(luid, shader_cache_dir(&params.storage_dir)).map_err(|e| format!("cannot create the D3D11/ANGLE device: {e}"))?);
    log::info!("Overlay {guid}: rendering with ANGLE on {}", device.adapter_name());

    // Servo's networking uses rustls; pick its crypto provider explicitly.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let servo = build_servo(&params, events.clone())?;
    let delegate = Rc::new(Delegate::default());
    servo.set_delegate(delegate.clone());

    outbox.send(RpcCall {
        renderer_ready: Some(Box::new(RendererReadyMessage { has_dx_shared_textures_support: true })),
        ..Default::default()
    });

    let mut app = App {
        guid,
        servo,
        delegate,
        outbox,
        device,
        audio: Audio::new(false, events),
        controls: Controls::default(),
        overlay: None,
        devtools_port: None,
        exit: None,
    };
    let result = app.event_loop(receiver);

    // Dropping Servo shuts it down gracefully: cookies (cookie_jar.json) are only written
    // then. Never hang on it, but leave it time; the plugin kills the process only after
    // SHUTDOWN_GRACE + 5 s (RenderProcess.cs).
    std::thread::spawn(|| {
        std::thread::sleep(SHUTDOWN_GRACE);
        log::warn!("Servo did not shut down in time");
        std::process::exit(0);
    });
    drop(app);
    result
}

/// The plugin replaces a renderer (restart, dev tools, plugin reload) without waiting for the old
/// one, which still saves its cookies into the same profile for up to SHUTDOWN_GRACE (and is
/// killed 15 s after being asked to stop). Waits until no other renderer holds the profile.
fn lock_storage(storage: &Path) -> Result<std::fs::File, String> {
    const WAIT: Duration = Duration::from_secs(20);
    std::fs::create_dir_all(storage).map_err(|e| format!("cannot create {}: {e}", storage.display()))?;
    let path = storage.join("renderer.lock");
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let deadline = Instant::now() + WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(format!("{} is still used by another renderer", storage.display()));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(format!("cannot lock {}: {error}", path.display())),
        }
    }
}

/// ANGLE's compiled-program cache, shared by all overlays: `<storage>/shader-cache/<build>`,
/// next to the per-overlay profile directories. Keyed by the renderer build (size and mtime of
/// the exe), so a new renderer (and its ANGLE) never loads programs compiled by an old one.
fn shader_cache_dir(storage_dir: &str) -> Option<PathBuf> {
    let exe = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
    let modified = exe.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let storage_root = Path::new(storage_dir).parent()?;
    Some(storage_root.join("shader-cache").join(format!("{:x}-{modified:x}", exe.len())))
}

/// A currently free TCP port on 127.0.0.1.
fn free_local_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| format!("no free devtools port: {e}"))?;
    listener.local_addr().map(|address| address.port()).map_err(|e| format!("no free devtools port: {e}"))
}

fn build_servo(params: &RenderParams, events: Sender<Event>) -> Result<Servo, String> {
    let storage = PathBuf::from(&params.storage_dir);
    std::fs::create_dir_all(&storage).map_err(|e| format!("cannot create {}: {e}", storage.display()))?;

    // Each overlay has its own process and profile directory, so cookies, localStorage
    // and caches are isolated per overlay (as with upstream's per-overlay CEF cache).
    let http_cache = storage.join("http-cache.sqlite3").display().to_string();
    let opts = Opts { config_dir: Some(storage), ..Opts::default() };
    let preferences = Preferences {
        // Overlays are composited over the game: clear to transparent, not white.
        shell_background_color_rgba: [0.0, 0.0, 0.0, 0.0],
        devtools_server_enabled: params.dev_tools,
        // Servo reports the configured port, not the bound one, so "127.0.0.1:0" would be
        // announced as port 0: pick a free port up front.
        devtools_server_listen_address: if params.dev_tools { format!("127.0.0.1:{}", free_local_port()?) } else { String::new() },
        // One small page per process: Servo's default pools are sized for a browser. A single
        // layout thread (no Stylo pool) measured ~8% less renderer CPU on a DPS meter.
        layout_threads: 1,
        thread_pool_workers_max: 2,
        thread_pool_async_runtime_workers_max: 2,
        thread_pool_webrender_workers_max: 2,
        thread_pool_canvas_workers: 0,
        // No caret blink repaints while a text field has focus.
        editing_caret_blink_time: 0,
        // Remote overlays (e.g. GitHub Pages) load from disk on restart instead of the network.
        network_http_disk_cache: http_cache,
        ..Preferences::default()
    };

    Ok(ServoBuilder::default()
        .opts(opts)
        .preferences(preferences)
        .event_loop_waker(Box::new(Waker(events)))
        .build())
}

/// `text` as a JavaScript string literal.
fn js_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned())
}

/// Accepts what users type into the URL box ("localhost:8080/x" included).
fn parse_url(text: &str) -> Url {
    let text = text.trim();
    Url::parse(text)
        .ok()
        .filter(|url| !url.cannot_be_a_base() || matches!(url.scheme(), "about" | "data"))
        .or_else(|| Url::parse(&format!("http://{text}")).ok())
        .unwrap_or_else(|| Url::parse("about:blank").expect("valid URL"))
}

impl App {
    fn event_loop(&mut self, receiver: Receiver<Event>) -> Result<(), String> {
        loop {
            let first = match self.overlay.as_ref().and_then(|o| o.deadline(Instant::now())) {
                Some(deadline) => match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(event) => Some(event),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                },
                None => Some(receiver.recv().map_err(|_| "event channel closed")?),
            };
            // Handle everything already queued before doing any Servo work.
            for event in first.into_iter().chain(receiver.try_iter()) {
                match event {
                    Event::Message(call) => self.handle_call(*call),
                    Event::Disconnected => self.exit = Some(Ok(())),
                    Event::Wake => {}
                    Event::AudioEnded { id, token } => self.audio_ended(&id, token),
                }
            }
            if let Some(result) = self.exit.take() {
                return result;
            }
            self.servo.spin_event_loop();
            self.handle_page_events();
            self.tick(Instant::now());
        }
    }

    fn send(&self, call: RpcCall) {
        self.outbox.send(call);
    }

    fn handle_call(&mut self, call: RpcCall) {
        if let Some(msg) = call.new_overlay {
            return self.create_overlay(&msg);
        }
        if call.remove_overlay.is_some() {
            log::info!("Overlay removed, shutting down");
            self.exit = Some(Ok(()));
            return;
        }
        if let Some(msg) = call.mute {
            return self.audio.set_muted(msg.mute);
        }
        if let Some(msg) = call.select_result {
            return self.controls.select_result(&msg);
        }
        if let Some(msg) = call.dialog_result {
            return self.controls.dialog_result(&msg);
        }
        if call.debug.is_some() {
            match self.devtools_port {
                Some(port) => self.send_devtools(port),
                None => log::info!("Devtools are off; the plugin restarts the renderer with devtools enabled"),
            }
            return;
        }
        let guid = self.guid;
        let Some(overlay) = self.overlay.as_mut() else {
            return log::warn!("message for overlay {guid} before NewOverlay");
        };
        if let Some(msg) = call.navigate {
            let url = parse_url(&msg.url);
            if overlay.webview.url().as_ref() == Some(&url) {
                overlay.webview.reload();
            } else {
                overlay.webview.load(url);
            }
        } else if let Some(msg) = call.resize_overlay {
            overlay.webview.resize(PhysicalSize::new(msg.width.max(1) as u32, msg.height.max(1) as u32));
            overlay.needs_paint = true;
            overlay.hit_test = None;
        } else if let Some(msg) = call.inject_user_css {
            overlay.css = msg.css;
            overlay.apply_css();
        } else if let Some(msg) = call.zoom {
            overlay.webview.set_page_zoom(zoom_factor(msg.zoom));
        } else if let Some(msg) = call.mouse_button {
            self.handle_mouse(&msg);
        } else if let Some(msg) = call.key_event {
            for event in overlay.keys.translate(msg.msg, msg.w_param, msg.l_param) {
                overlay.webview.notify_input_event(InputEvent::Keyboard(event));
            }
        } else if let Some(msg) = call.framerate {
            overlay.clock.set_framerate(msg.framerate);
        } else if let Some(msg) = call.visibility {
            if msg.visible != overlay.visible {
                overlay.visible = msg.visible;
                if msg.visible {
                    overlay.webview.show();
                    overlay.needs_paint = true;
                } else {
                    overlay.webview.hide();
                }
            }
        } else if let Some(msg) = call.focus {
            overlay.webview.set_focused(msg.focused);
        }
    }

    fn create_overlay(&mut self, msg: &NewOverlayMessage) {
        if Guid::from_slice(&msg.guid) != Some(self.guid) {
            return log::warn!("NewOverlay for a different overlay ignored");
        }
        self.overlay = None; // a repeated NewOverlay replaces the overlay
        let size = PhysicalSize::new(msg.width.max(1) as u32, msg.height.max(1) as u32);
        let clock = FrameClock::new(msg.framerate);
        let frame = match FrameContext::new(self.guid, &self.device, size, clock.clone()) {
            Ok(frame) => frame,
            Err(error) => return self.fail(error),
        };

        let user_content = Rc::new(UserContentManager::new(&self.servo));
        user_content.add_script(Rc::new(UserScript::new(audio::SHIM.to_owned(), None)));
        user_content.add_script(Rc::new(UserScript::new(ANIMATE_SHIM.to_owned(), None)));

        let webview = WebViewBuilder::new(&self.servo, frame.clone())
            .url(parse_url(&msg.url))
            .hidpi_scale_factor(Scale::new(if msg.dpi_scale > 0.0 { msg.dpi_scale } else { 1.0 }))
            .user_content_manager(user_content)
            .delegate(self.delegate.clone())
            .build();
        // Servo starts every WebView focused; the overlay gets focus only from a Focus message
        // (otherwise autofocus and a blinking caret run, and repaint, in the background).
        webview.set_focused(false);
        webview.set_page_zoom(zoom_factor(msg.zoom));
        if !msg.visible {
            webview.hide();
        }
        self.audio.set_muted(msg.muted);
        log::info!("Overlay '{}' created at {}x{}: {}", msg.id, size.width, size.height, msg.url);

        self.overlay = Some(Overlay {
            webview,
            frame,
            clock,
            keys: KeyTranslator::default(),
            css: msg.custom_css.clone(),
            visible: msg.visible,
            needs_paint: true,
            last_paint: None,
            mouse: None,
            reported_cursor: None,
            hit_test: None,
        });
        self.announce_frame_buffer();
    }

    fn fail(&mut self, error: String) {
        self.exit = Some(Err(error));
    }

    fn handle_mouse(&mut self, msg: &MouseButtonMessage) {
        let Some(overlay) = self.overlay.as_mut() else { return };
        let webview = &overlay.webview;
        if msg.leaving {
            webview.notify_input_event(InputEvent::MouseLeftViewport(MouseLeftViewportEvent::default()));
            overlay.mouse = None;
            return;
        }
        let point = WebViewPoint::Device(DevicePoint::new(msg.x, msg.y));
        if overlay.mouse != Some((msg.x, msg.y)) {
            overlay.mouse = Some((msg.x, msg.y));
            webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(point)));
        }
        for button in input::mouse_buttons(msg.down) {
            webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                MouseButtonAction::Down,
                button,
                point,
            )));
        }
        for button in input::mouse_buttons(msg.up) {
            webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                MouseButtonAction::Up,
                button,
                point,
            )));
        }
        if msg.wheel_x != 0.0 || msg.wheel_y != 0.0 {
            let delta = WheelDelta {
                x: msg.wheel_x as f64 * input::WHEEL_PIXELS_PER_NOTCH,
                y: msg.wheel_y as f64 * input::WHEEL_PIXELS_PER_NOTCH,
                z: 0.0,
                mode: WheelMode::DeltaPixel,
            };
            webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(delta, point)));
        }
        self.update_cursor();
    }

    /// Reports the cursor under the mouse, or `BrowsingwayNoCapture` over transparent
    /// pixels so the plugin lets clicks through to the game. The one-pixel lookup is
    /// cached per (position, frame).
    fn update_cursor(&mut self) {
        let Some(overlay) = self.overlay.as_mut() else { return };
        let Some((x, y)) = overlay.mouse else { return };
        let position = (x.max(0.0) as u32, y.max(0.0) as u32);
        let frame = overlay.frame.frames_presented();
        let transparent = match overlay.hit_test {
            Some((cached_position, cached_frame, transparent)) if cached_position == position && cached_frame == frame => {
                transparent
            }
            _ => {
                let transparent = overlay.frame.alpha_at(position.0, position.1) == Some(0);
                overlay.hit_test = Some((position, frame, transparent));
                transparent
            }
        };
        let cursor = if transparent { BwCursor::BrowsingwayNoCapture } else { input::cursor_to_protocol(overlay.webview.cursor()) };
        if overlay.reported_cursor != Some(cursor) {
            overlay.reported_cursor = Some(cursor);
            self.send(RpcCall {
                set_cursor: Some(Box::new(SetCursorMessage { cursor, guid: self.guid.to_vec() })),
                ..Default::default()
            });
        }
    }

    fn handle_page_events(&mut self) {
        let events = std::mem::take(&mut *self.delegate.events.borrow_mut());
        for event in events {
            match event {
                PageEvent::NewFrame => {
                    if let Some(overlay) = self.overlay.as_mut() {
                        overlay.needs_paint = true;
                    }
                }
                // Read back through `WebView::cursor()` in `update_cursor`: Servo starts
                // with `Cursor::Pointer` without notifying, so tracking events alone is not enough.
                PageEvent::Cursor => self.update_cursor(),
                PageEvent::LoadStatus(status) => {
                    // A new document: the sounds of the old one have no element left to stop them.
                    if status == LoadStatus::Started {
                        self.audio.stop_all();
                    }
                    if let Some(overlay) = self.overlay.as_ref()
                        && matches!(status, LoadStatus::HeadParsed | LoadStatus::Complete)
                        && !overlay.css.is_empty()
                    {
                        overlay.apply_css();
                    }
                }
                PageEvent::ShowControl(control) => {
                    if let Some(call) = self.controls.show(self.guid, *control) {
                        self.send(call);
                    }
                }
                PageEvent::HideControl(id) => {
                    if let Some(call) = self.controls.hide(self.guid, id) {
                        self.send(call);
                    }
                }
                PageEvent::Console(level, message) => match audio::parse(&message) {
                    Some(Ok(command)) => {
                        let evicted = self.audio.handle(command);
                        self.call_audio_shim(evicted.iter().map(|src| format!("evicted({})", js_string(src))));
                    }
                    Some(Err(error)) => log::warn!("bad audio bridge message: {error}"),
                    None => log::log!(target: "console", console_log_level(level), "{message}"),
                },
                PageEvent::Crashed(reason) => {
                    // The plugin restarts crashed renderers.
                    self.fail(format!("page crashed: {reason}"));
                }
                PageEvent::DevTools(port) => {
                    log::info!("Devtools listening on 127.0.0.1:{port}");
                    self.devtools_port = Some(port);
                    self.send_devtools(port);
                }
            }
        }
        self.announce_frame_buffer();
    }

    fn send_devtools(&self, port: u16) {
        self.send(RpcCall {
            dev_tools: Some(Box::new(DevToolsMessage { guid: self.guid.to_vec(), port })),
            ..Default::default()
        });
    }

    fn announce_frame_buffer(&self) {
        if let Some(message) = self.overlay.as_ref().and_then(|o| o.frame.take_announcement()) {
            self.send(RpcCall { frame_buffer: Some(Box::new(message)), ..Default::default() });
        }
    }

    /// Runs due animation ticks and paints at most once per frame interval.
    fn tick(&mut self, now: Instant) {
        let Some(overlay) = self.overlay.as_mut() else { return };
        if !overlay.visible {
            return;
        }
        overlay.clock.tick_if_due(now);
        if overlay.paint_deadline(now).is_some_and(|deadline| now >= deadline) {
            overlay.needs_paint = false;
            overlay.last_paint = Some(now);
            overlay.webview.paint();
            overlay.frame.present();
            self.announce_frame_buffer();
            self.update_cursor();
        }
    }

    fn audio_ended(&mut self, id: &str, token: u32) {
        self.audio.forget(id, token);
        self.call_audio_shim([format!("ended({}, {token})", js_string(id))]);
    }

    /// Calls `window.__browsingwayAudio.<call>` in the page for each call.
    fn call_audio_shim(&self, calls: impl IntoIterator<Item = String>) {
        let Some(overlay) = self.overlay.as_ref() else { return };
        for call in calls {
            overlay.webview.evaluate_javascript(format!("window.__browsingwayAudio && window.__browsingwayAudio.{call}"), |_| {});
        }
    }
}

/// Page warnings and errors go to the plugin log; everything else only at debug level.
fn console_log_level(level: ConsoleLogLevel) -> log::Level {
    match log::Level::from(level) {
        log::Level::Error => log::Level::Error,
        log::Level::Warn => log::Level::Warn,
        _ => log::Level::Debug,
    }
}

fn zoom_factor(percent: f32) -> f32 {
    if percent > 0.0 { (percent / 100.0).clamp(0.1, 5.0) } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_forgiving() {
        assert_eq!(parse_url("https://example.org/a").as_str(), "https://example.org/a");
        assert_eq!(parse_url("localhost:8080/x").as_str(), "http://localhost:8080/x");
        assert_eq!(parse_url("about:blank").as_str(), "about:blank");
        assert_eq!(parse_url("file:///C:/overlay/index.html").scheme(), "file");
        assert_eq!(parse_url("data:text/html,hi").scheme(), "data");
    }

    #[test]
    fn zoom_is_clamped() {
        assert_eq!(zoom_factor(100.0), 1.0);
        assert_eq!(zoom_factor(0.0), 1.0);
        assert_eq!(zoom_factor(1000.0), 5.0);
    }
}
