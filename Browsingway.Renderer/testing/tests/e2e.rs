//! End-to-end test: drives a real renderer over the real IPC protocol, acting as the Browsingway
//! plugin (named pipes, frames read back from the renderer's shared D3D11 textures). Set
//! BW_RENDERER_EXE to a renderer with its DLLs next to it, e.g. the plugin's `out/renderer`
//! after a build (`cargo build --release`, then `dotnet build`).
#![cfg(windows)]

use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use base64::Engine;
use bw_ffi::shm::SharedMemory;
use bw_protocol::*;
use bw_testing::{PipeServers, SharedTextureReader, take_fresh_slot};

#[path = "pgo/server.rs"]
mod pgo_server;

const GUID: Guid = Guid([0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 1, 2, 3, 4, 5, 6, 7, 8]);
const TIMEOUT: Duration = Duration::from_secs(60);

struct Frame {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Frame {
    /// RGBA at (x, y), top-left origin (the channel stores rows bottom-up).
    fn rgba(&self, x: usize, y: usize) -> [u8; 4] {
        assert!(x < self.width && y < self.height, "pixel ({x},{y}) outside {}x{}", self.width, self.height);
        let row = self.height - 1 - y;
        let i = (row * self.width + x) * 4;
        self.pixels[i..i + 4].try_into().unwrap()
    }
}

/// The plugin side of one frame channel: the header says which slot is newest, the slots are
/// shared textures (read back here; the plugin draws them directly).
struct Channel {
    shm: SharedMemory,
    textures: Vec<u64>,
    reader: SharedTextureReader,
    front: usize,
    received: usize,
}

impl Channel {
    fn open(msg: &FrameBufferMessage) -> Channel {
        assert!(msg.flip_y);
        assert_eq!(msg.texture_handles.len(), FRAME_SLOTS);
        let shm = SharedMemory::open(&msg.channel).unwrap();
        assert_eq!(shm.words()[0].load(Ordering::Acquire), FRAME_CHANNEL_MAGIC);
        let reader = SharedTextureReader::new().expect("D3D11 device for reading frames");
        Channel { shm, textures: msg.texture_handles.clone(), reader, front: 2, received: 0 }
    }

    fn try_consume(&mut self) -> bool {
        let fresh = take_fresh_slot(&self.shm.words()[1], &mut self.front);
        self.received += usize::from(fresh);
        fresh
    }

    fn frame(&self) -> Frame {
        let (width, height, pixels) = self.reader.read(self.textures[self.front]).expect("read the frame texture");
        Frame { width: width as usize, height: height as usize, pixels }
    }
}

struct Plugin {
    child: Child,
    writer: Option<BufWriter<File>>,
    messages: Receiver<RpcCall>,
    channel: Option<Channel>,
    cursor: Option<Cursor>,
    _dir: TempDir,
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The renderer to test. It needs its DLLs (ANGLE, d3dcompiler) next to it, which only the
/// plugin's build output has, so there is no default: a missing variable would only time out.
fn renderer_exe() -> PathBuf {
    std::env::var_os("BW_RENDERER_EXE")
        .map(PathBuf::from)
        .expect("set BW_RENDERER_EXE to the plugin's out/renderer/browsingway-renderer.exe (after `dotnet build`)")
}

/// Opens both pipes on a helper thread: opening blocks until the renderer connects, and a
/// renderer that dies first must fail the test instead of hanging it.
fn accept_with_timeout(servers: PipeServers, child: &mut Child) -> (File, File) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(servers.accept()));
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(pipes) => return pipes.expect("accept the renderer's pipes"),
            Err(_) if Instant::now() >= deadline => panic!("the renderer did not open its pipes"),
            Err(_) => assert!(child.try_wait().unwrap().is_none(), "the renderer exited before opening its pipes"),
        }
    }
}

impl Plugin {
    fn start() -> Plugin {
        Self::start_with(None, false)
    }

    fn start_with(storage: Option<&Path>, dev_tools: bool) -> Plugin {
        let dir = std::env::temp_dir().join(format!("bw-e2e-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        let servers = PipeServers::create(&format!("e2e-{}-{}", std::process::id(), rand_suffix())).unwrap();
        let params = RenderParams {
            cef_assembly_dir: String::new(),
            cef_cache_dir: String::new(),
            dalamud_assembly_dir: String::new(),
            dxgi_adapter_luid_high: 0,
            dxgi_adapter_luid_low: 0,
            ipc_channel_name: servers.channel.clone(),
            keep_alive_handle_name: String::new(),
            parent_pid: std::process::id() as i32,
            guid: GUID.to_vec(),
            storage_dir: storage.map_or_else(|| dir.join("storage"), Path::to_path_buf).display().to_string(),
            dev_tools,
        };
        let arg = base64::engine::general_purpose::STANDARD.encode(params.to_bytes());
        let mut command = Command::new(renderer_exe());
        command.arg(arg).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::inherit());
        let mut child = command.spawn().expect("spawn renderer");

        let (writer, reader) = accept_with_timeout(servers, &mut child);
        let writer = Some(BufWriter::new(writer));
        let (tx, messages) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            while let Ok(Some(call)) = read_message(&mut reader) {
                if tx.send(call).is_err() {
                    break;
                }
            }
        });
        Plugin { child, writer, messages, channel: None, cursor: None, _dir: TempDir(dir) }
    }

    fn send(&mut self, call: RpcCall) {
        write_message(self.writer.as_mut().expect("pipe open"), &call).expect("send to renderer");
    }

    /// Waits for a message matching `pick`, handling FrameBuffer/SetCursor on the way.
    fn wait_for<T>(&mut self, what: &str, mut pick: impl FnMut(&RpcCall) -> Option<T>) -> T {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call = self.messages.recv_timeout(remaining).unwrap_or_else(|_| panic!("timed out waiting for {what}"));
            self.observe(&call);
            if let Some(value) = pick(&call) {
                return value;
            }
        }
    }

    fn observe(&mut self, call: &RpcCall) {
        if let Some(msg) = &call.frame_buffer {
            self.channel = Some(Channel::open(msg));
        }
        if let Some(msg) = &call.set_cursor {
            self.cursor = Some(msg.cursor);
        }
    }

    fn drain(&mut self) {
        while let Ok(call) = self.messages.try_recv() {
            self.observe(&call);
        }
    }

    /// Polls the frame channel (as the plugin does once per game frame) until `check` passes.
    fn wait_for_frame(&mut self, what: &str, check: impl Fn(&Frame) -> bool) -> Frame {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.drain();
            if let Some(channel) = self.channel.as_mut() {
                channel.try_consume();
                if channel.received > 0 {
                    let frame = channel.frame();
                    if check(&frame) {
                        return frame;
                    }
                }
            }
            if Instant::now() >= deadline {
                let state = self.channel.as_ref().map(|c| {
                    let f = c.frame();
                    format!("{} frames of {}x{}, (10,10)={:?}", c.received, f.width, f.height, f.rgba(10, 10))
                });
                panic!("timed out waiting for frame: {what}; channel: {state:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_cursor(&mut self, expected: Cursor) {
        let deadline = Instant::now() + TIMEOUT;
        while self.cursor != Some(expected) {
            if let Ok(call) = self.messages.recv_timeout(Duration::from_millis(50)) {
                self.observe(&call);
            }
            assert!(Instant::now() < deadline, "cursor stayed {:?}, expected {expected:?}", self.cursor);
        }
    }

    fn mouse(&mut self, x: f32, y: f32, down: u32, up: u32) {
        self.send(RpcCall {
            mouse_button: Some(Box::new(MouseButtonMessage {
                guid: GUID.to_vec(),
                double: 0,
                down,
                leaving: false,
                modifier: 0,
                up,
                wheel_x: 0.0,
                wheel_y: 0.0,
                x,
                y,
            })),
            ..Default::default()
        });
    }

    fn click(&mut self, x: f32, y: f32) {
        self.mouse(x, y, 0, 0);
        self.mouse(x, y, MouseButton::Primary as u32, 0);
        self.mouse(x, y, 0, MouseButton::Primary as u32);
    }

    fn key(&mut self, msg: i32, wparam: i32, scancode: i32) {
        let lparam = 1 | (scancode << 16) | if msg == 0x101 { 3 << 30 } else { 0 };
        self.send(RpcCall {
            key_event: Some(Box::new(KeyEventMessage { guid: GUID.to_vec(), msg, w_param: wparam, l_param: lparam })),
            ..Default::default()
        });
    }

    fn press_named(&mut self, vk: i32, scancode: i32) {
        self.key(0x100, vk, scancode);
        self.key(0x101, vk, scancode);
    }

    fn type_char(&mut self, vk: i32, scancode: i32, ch: char) {
        self.key(0x100, vk, scancode);
        self.key(0x102, ch as i32, scancode);
        self.key(0x101, vk, scancode);
    }

    /// Number of fresh frames published within `duration`.
    fn count_frames(&mut self, duration: Duration) -> usize {
        let start = self.channel.as_ref().unwrap().received;
        let end = Instant::now() + duration;
        while Instant::now() < end {
            self.drain();
            self.channel.as_mut().unwrap().try_consume();
            std::thread::sleep(Duration::from_millis(2));
        }
        self.channel.as_ref().unwrap().received - start
    }

    fn new_overlay(&mut self, url: &str, width: i32, height: i32, framerate: i32) {
        self.send(RpcCall {
            new_overlay: Some(Box::new(NewOverlayMessage {
                framerate,
                guid: GUID.to_vec(),
                id: "e2e".into(),
                height,
                url: url.into(),
                width,
                zoom: 100.0,
                muted: false,
                custom_css: String::new(),
                dpi_scale: 1.0,
                visible: true,
            })),
            ..Default::default()
        });
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn rand_suffix() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
}

/// tests/e2e.html, served over HTTP (a file:// URL would need a platform-specific path).
fn page_url() -> String {
    serve(include_str!("e2e.html"))
}

fn close(a: [u8; 4], b: [u8; 4]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 8)
}

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

#[test]
fn renderer_end_to_end() {
    // 1. Handshake.
    let mut plugin = Plugin::start();
    plugin.wait_for("RendererReady", |c| c.renderer_ready.as_ref().map(|_| ()));

    // 2. First frame: opaque red box on a transparent page, user script injected.
    plugin.new_overlay(&page_url(), 200, 200, 60);
    let msg = plugin.wait_for("FrameBuffer", |c| c.frame_buffer.as_ref().map(|f| (**f).clone()));
    assert_eq!((msg.width, msg.height), (200, 200));
    let frame = plugin.wait_for_frame("red box", |f| close(f.rgba(10, 10), RED) && close(f.rgba(5, 95), GREEN));
    assert_eq!(frame.rgba(150, 10)[3], 0, "page background must be transparent");
    eprintln!("[e2e] first frame ok (transparent background, audio shim present)");

    // 3. Hit testing: transparent pixels let the mouse through, the box shows its CSS cursor.
    plugin.mouse(150.0, 10.0, 0, 0);
    plugin.wait_for_cursor(Cursor::BrowsingwayNoCapture);
    plugin.mouse(10.0, 10.0, 0, 0);
    plugin.wait_for_cursor(Cursor::Pointer);
    plugin.mouse(10.0, 130.0, 0, 0); // the <input> shows a text cursor
    plugin.wait_for_cursor(Cursor::Text);
    eprintln!("[e2e] click-through hit testing + cursor ok");

    // 4. Mouse click reaches the page.
    plugin.click(10.0, 10.0);
    plugin.wait_for_frame("clicked box turns blue", |f| close(f.rgba(10, 10), BLUE));
    eprintln!("[e2e] mouse click ok");

    // 5. Keyboard: focus the input and type "hi" through WM_KEYDOWN/WM_CHAR/WM_KEYUP.
    plugin.send(RpcCall { focus: Some(Box::new(FocusMessage { guid: GUID.to_vec(), focused: true })), ..Default::default() });
    plugin.click(10.0, 130.0);
    std::thread::sleep(Duration::from_millis(500));
    plugin.type_char(0x48, 0x23, 'h');
    plugin.type_char(0x49, 0x17, 'i');
    plugin.wait_for_frame("typed text turns status green", |f| close(f.rgba(50, 70), GREEN));
    eprintln!("[e2e] keyboard ok");

    // 6. Custom CSS is applied to the live document.
    plugin.send(RpcCall {
        inject_user_css: Some(Box::new(InjectUserCssMessage {
            guid: GUID.to_vec(),
            css: "#status { background: rgb(255, 255, 0) !important; }".into(),
        })),
        ..Default::default()
    });
    plugin.wait_for_frame("custom css", |f| close(f.rgba(50, 70), [255, 255, 0, 255]));
    plugin.send(RpcCall {
        inject_user_css: Some(Box::new(InjectUserCssMessage { guid: GUID.to_vec(), css: String::new() })),
        ..Default::default()
    });
    plugin.wait_for_frame("custom css removed", |f| close(f.rgba(50, 70), GREEN));
    eprintln!("[e2e] custom css ok");

    // 7. confirm(): forwarded as ShowDialog, answered with DialogResult.
    plugin.press_named(0x73, 0x3E); // F4 -> confirm()
    let dialog = plugin.wait_for("ShowDialog", |c| c.show_dialog.as_ref().map(|d| (**d).clone()));
    assert_eq!(dialog.kind, DialogKind::Confirm);
    assert_eq!(dialog.message.as_deref(), Some("continue?"));
    plugin.send(RpcCall {
        dialog_result: Some(Box::new(DialogResultMessage {
            guid: GUID.to_vec(),
            control_id: dialog.control_id,
            confirmed: true,
            value: None,
        })),
        ..Default::default()
    });
    plugin.wait_for_frame("confirm accepted", |f| close(f.rgba(50, 70), [0, 255, 255, 255]));
    // prompt() with a typed answer.
    plugin.press_named(0x75, 0x40); // F6 -> prompt()
    let dialog = plugin.wait_for("ShowDialog", |c| c.show_dialog.as_ref().map(|d| (**d).clone()));
    assert_eq!((dialog.kind, dialog.default_value.as_deref()), (DialogKind::Prompt, Some("x")));
    plugin.send(RpcCall {
        dialog_result: Some(Box::new(DialogResultMessage {
            guid: GUID.to_vec(),
            control_id: dialog.control_id,
            confirmed: true,
            value: Some("servo".into()),
        })),
        ..Default::default()
    });
    plugin.wait_for_frame("prompt answered", |f| close(f.rgba(50, 70), [128, 0, 128, 255]));
    eprintln!("[e2e] dialogs ok");

    // 7b. <audio>: the shim fetches the sound, the renderer decodes and plays it (or, with no
    // audio device as on CI, finishes it at once) and reports "ended" back into the page.
    plugin.press_named(0x76, 0x41); // F7 -> new Audio(wav).play()
    plugin.wait_for_frame("audio ended event", |f| close(f.rgba(50, 70), [255, 128, 0, 255]));
    eprintln!("[e2e] audio bridge ok");

    // 8. <select>: the popup is drawn by the plugin; choose "Gamma" from the optgroup.
    plugin.click(50.0, 160.0);
    let select = plugin.wait_for("ShowSelect", |c| c.show_select.as_ref().map(|s| (**s).clone()));
    let options = select.options.clone().unwrap();
    let labels: Vec<_> = options.iter().map(|o| (o.label.clone().unwrap(), o.is_group)).collect();
    assert_eq!(
        labels,
        vec![("Alpha".into(), false), ("Beta".into(), false), ("More".into(), true), ("Gamma".into(), false)]
    );
    let gamma = options.iter().find(|o| o.label.as_deref() == Some("Gamma")).unwrap().index;
    plugin.send(RpcCall {
        select_result: Some(Box::new(SelectResultMessage {
            guid: GUID.to_vec(),
            control_id: select.control_id,
            selected: Some(vec![gamma]),
            submitted: true,
        })),
        ..Default::default()
    });
    plugin.wait_for_frame("select changed", |f| close(f.rgba(50, 70), [255, 0, 255, 255]));
    eprintln!("[e2e] select popup ok");

    // 9. Zoom 200%: the 100px box now covers x = 150.
    plugin.send(RpcCall { zoom: Some(Box::new(ZoomMessage { guid: GUID.to_vec(), zoom: 200.0 })), ..Default::default() });
    plugin.wait_for_frame("zoomed", |f| close(f.rgba(150, 10), BLUE));
    plugin.send(RpcCall { zoom: Some(Box::new(ZoomMessage { guid: GUID.to_vec(), zoom: 100.0 })), ..Default::default() });
    plugin.wait_for_frame("unzoomed", |f| f.rgba(150, 10)[3] == 0);
    eprintln!("[e2e] zoom ok");

    // 10. Framerate limit with a requestAnimationFrame animation.
    plugin.press_named(0x71, 0x3C); // F2 -> start animation
    plugin.send(RpcCall { framerate: Some(Box::new(FramerateMessage { guid: GUID.to_vec(), framerate: 5 })), ..Default::default() });
    std::thread::sleep(Duration::from_millis(500));
    let slow = plugin.count_frames(Duration::from_secs(2));
    plugin.send(RpcCall { framerate: Some(Box::new(FramerateMessage { guid: GUID.to_vec(), framerate: 30 })), ..Default::default() });
    std::thread::sleep(Duration::from_millis(500));
    let fast = plugin.count_frames(Duration::from_secs(2));
    eprintln!("[e2e] frames in 2s: {slow} at 5 fps, {fast} at 30 fps");
    assert!((4..=12).contains(&slow), "5 fps produced {slow} frames in 2s");
    assert!(fast > slow * 2, "30 fps ({fast}) should clearly beat 5 fps ({slow})");

    // 11. Hidden overlays do not paint, even while animating.
    plugin.send(RpcCall { visibility: Some(Box::new(VisibilityMessage { guid: GUID.to_vec(), visible: false })), ..Default::default() });
    std::thread::sleep(Duration::from_millis(300));
    let hidden = plugin.count_frames(Duration::from_secs(1));
    assert_eq!(hidden, 0, "hidden overlay painted {hidden} frames");
    plugin.send(RpcCall { visibility: Some(Box::new(VisibilityMessage { guid: GUID.to_vec(), visible: true })), ..Default::default() });
    let shown = plugin.count_frames(Duration::from_secs(1));
    assert!(shown > 0, "overlay did not resume painting");
    plugin.press_named(0x72, 0x3D); // F3 -> stop animation
    eprintln!("[e2e] hidden overlay paints nothing ok ({shown} frames after showing)");

    // 12. Resize: a new channel with the new size.
    plugin.send(RpcCall {
        resize_overlay: Some(Box::new(ResizeOverlayMessage { guid: GUID.to_vec(), width: 320, height: 240 })),
        ..Default::default()
    });
    let resized = plugin.wait_for("FrameBuffer after resize", |c| {
        c.frame_buffer.as_ref().filter(|f| f.width == 320).map(|f| (**f).clone())
    });
    assert_eq!(resized.height, 240);
    plugin.wait_for_frame("frame after resize", |f| f.width == 320 && close(f.rgba(10, 10), BLUE));
    eprintln!("[e2e] resize ok");

    // 13. Navigate, then RemoveOverlay ends the process cleanly.
    plugin.send(RpcCall {
        navigate: Some(Box::new(NavigateMessage {
            guid: GUID.to_vec(),
            url: "data:text/html,<body style='margin:0;background:rgb(0,255,0)'></body>".into(),
        })),
        ..Default::default()
    });
    plugin.wait_for_frame("navigated", |f| close(f.rgba(300, 200), GREEN));
    eprintln!("[e2e] navigate ok");
    plugin.send(RpcCall { remove_overlay: Some(Box::new(RemoveOverlayMessage { guid: GUID.to_vec() })), ..Default::default() });
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = plugin.child.try_wait().unwrap() {
            assert!(status.success(), "renderer exited with {status}");
            break;
        }
        assert!(Instant::now() < deadline, "renderer did not exit after RemoveOverlay");
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("[e2e] clean shutdown ok");
}

#[test]
fn renderer_exits_when_the_plugin_disappears() {
    let mut plugin = Plugin::start();
    plugin.wait_for("RendererReady", |c| c.renderer_ready.as_ref().map(|_| ()));
    plugin.new_overlay("about:blank", 64, 64, 30);
    plugin.wait_for("FrameBuffer", |c| c.frame_buffer.as_ref().map(|_| ()));
    // Closing our pipe ends is what happens when the game process dies.
    plugin.writer = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while plugin.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "renderer outlived the plugin");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Serves `body` for every request on 127.0.0.1 (localStorage needs a real origin;
/// file:// documents have an opaque origin in Servo).
fn serve(body: &'static str) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{address}/")
}

#[test]
fn webgl_frames_reach_the_overlay() {
    // The canvas is cleared to blue by WebGL; red means getContext('webgl') returned nothing.
    let url = serve(
        "<body style='margin:0'><canvas id=c width=40 height=40></canvas><script>\
         const gl = document.getElementById('c').getContext('webgl');\
         if (gl) { gl.clearColor(0, 0, 1, 1); gl.clear(gl.COLOR_BUFFER_BIT); }\
         else document.body.style.background = 'rgb(255,0,0)';</script></body>",
    );
    let mut plugin = Plugin::start();
    plugin.wait_for("RendererReady", |c| c.renderer_ready.as_ref().map(|_| ()));
    plugin.new_overlay(&url, 64, 64, 30);
    let frame = plugin.wait_for_frame("WebGL canvas drawn", |f| close(f.rgba(10, 10), BLUE) || close(f.rgba(10, 10), [255, 0, 0, 255]));
    assert!(close(frame.rgba(10, 10), BLUE), "WebGL is unavailable: getContext('webgl') returned null");
}

#[test]
fn element_animate_runs_and_finishes() {
    // Servo has no Element.animate(); overlays wait for its "finish" (mopimopi hides faded-out
    // elements then). The square turns blue on "finish", at full opacity again (fill: none).
    let url = serve(
        "<body style='margin:0'><div id=d style='width:40px;height:40px;background:rgb(255,0,0)'></div><script>\
         const d = document.getElementById('d');\
         d.animate([{ opacity: 1 }, { opacity: 0.2 }], 300)\
          .addEventListener('finish', () => d.style.background = 'rgb(0,0,255)');</script></body>",
    );
    let mut plugin = Plugin::start();
    plugin.wait_for("RendererReady", |c| c.renderer_ready.as_ref().map(|_| ()));
    plugin.new_overlay(&url, 64, 64, 30);
    plugin.wait_for_frame("animation finished", |f| close(f.rgba(10, 10), BLUE));
}

#[test]
fn per_overlay_storage_is_isolated_and_persistent() {
    // localStorage and cookies written by one overlay process must survive a restart of that
    // overlay (same storage dir) and must not leak into another overlay (different dir).
    // Servo saves cookies only while shutting down, so this also checks the graceful exit.
    // Left square: localStorage; right square: a persistent cookie.
    let url = serve(
        "<body style='margin:0;display:flex'><div id=s style='width:40px;height:40px'></div>\
         <div id=c style='width:40px;height:40px;margin-left:10px'></div><script>\
         const color = had => had ? 'rgb(0,255,0)' : 'rgb(255,0,0)';\
         document.getElementById('s').style.background = color(localStorage.getItem('k') === 'v');\
         localStorage.setItem('k', 'v');\
         document.getElementById('c').style.background = color(document.cookie.includes('k=v'));\
         document.cookie = 'k=v; max-age=86400; path=/';</script></body>",
    );
    let storage_dir = std::env::temp_dir().join(format!("bw-e2e-profile-{}-{}", std::process::id(), rand_suffix()));
    let run = |dir: &Path, expected: [u8; 4]| {
        let mut plugin = Plugin::start_with(Some(dir), false);
        plugin.wait_for("RendererReady", |c| c.renderer_ready.as_ref().map(|_| ()));
        plugin.new_overlay(&url, 100, 64, 30);
        plugin.wait_for_frame("storage and cookie markers", |f| close(f.rgba(10, 10), expected) && close(f.rgba(60, 10), expected));
        plugin.send(RpcCall { remove_overlay: Some(Box::new(RemoveOverlayMessage { guid: GUID.to_vec() })), ..Default::default() });
        let deadline = Instant::now() + Duration::from_secs(20);
        while plugin.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "renderer did not exit");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    run(&storage_dir.join("a"), RED); // first visit
    run(&storage_dir.join("a"), GREEN); // persisted across restarts
    run(&storage_dir.join("b"), RED); // isolated from overlay "a"
    let _ = std::fs::remove_dir_all(&storage_dir);
}

#[test]
fn devtools_server_reports_a_reachable_port() {
    let mut plugin = Plugin::start_with(None, true);
    plugin.wait_for("RendererReady", |c| c.renderer_ready.as_ref().map(|_| ()));
    plugin.new_overlay("about:blank", 64, 64, 30);
    let port = plugin.wait_for("DevTools", |c| c.dev_tools.as_ref().map(|d| d.port));
    assert_ne!(port, 0, "the renderer must report the port the devtools server listens on");
    std::net::TcpStream::connect(("127.0.0.1", port)).expect("devtools server reachable on the reported port");
    eprintln!("[e2e] devtools on 127.0.0.1:{port} ok");
}

/// Workload for tools/build-pgo.sh, not a test: runs a DPS meter overlay fed by a fake ACT
/// (tests/pgo) for a minute, hovering over it for the second half, then lets the renderer exit
/// gracefully, so an instrumented renderer writes its profile (`LLVM_PROFILE_FILE`).
#[test]
#[ignore = "PGO training workload; run by tools/build-pgo.sh"]
fn pgo_training() {
    let mut plugin = Plugin::start();
    plugin.wait_for("RendererReady", |c| c.renderer_ready.as_ref().map(|_| ()));
    let url = pgo_server::start();
    eprintln!("[pgo_training] {url}");
    plugin.new_overlay(&url, 640, 480, 60);
    // The rows exist only once CombatData came in over the WebSocket and rendered: otherwise
    // the profile would be trained on a broken page.
    plugin.wait_for_frame("combat data rendered", |f| f.rgba(320, 60)[3] > 0);
    let start = Instant::now();
    let mut angle = 0f32;
    while start.elapsed() < Duration::from_secs(60) {
        if start.elapsed() > Duration::from_secs(30) {
            angle += 0.05;
            plugin.mouse(320.0 + 200.0 * angle.cos(), 240.0 + 150.0 * angle.sin(), 0, 0);
        }
        plugin.drain();
        if let Some(channel) = plugin.channel.as_mut() {
            channel.try_consume();
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    plugin.send(RpcCall { remove_overlay: Some(Box::new(RemoveOverlayMessage { guid: GUID.to_vec() })), ..Default::default() });
    let deadline = Instant::now() + Duration::from_secs(30);
    while plugin.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the renderer did not exit");
        plugin.drain();
        std::thread::sleep(Duration::from_millis(50));
    }
}
