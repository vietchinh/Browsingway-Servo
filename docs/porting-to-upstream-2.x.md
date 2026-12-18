# Porting the Servo renderer onto upstream 2.x

`servo` follows upstream's released `main` (merged by the Upstream sync workflow). Upstream's
`2.x` branch rewrites the plugin (Overlay.cs and Settings.cs are gone), so it cannot be merged;
when upstream gets close to releasing it, start a `servo-2.x` branch from `upstream/2.x` and port
the pieces below onto it. Map made against upstream/2.x at 14712cf (2026-05-01).

## What 2.x changes that matters here

| 2.x | Meaning for Servo |
|---|---|
| `Services/RenderProcessManager.cs`: one shared renderer process, `Crashed` event | We run one process per overlay. Replace it with a manager that owns one `RenderProcess` per overlay guid (today's `RenderProcess.cs` plus the lifecycle in `Overlay.Servo.cs`), or later one Servo instance with a WebView per overlay (much less memory). |
| `SyncOverlaysMessage` with `[OverlayState]` (url, size, framerate, zoom, muted, css, **js**) replaces NewOverlay / Resize / Zoom / Mute / InjectUserCss / Framerate | The renderer diffs each `OverlayState` against its WebView: missing creates it, changed size resizes, the rest maps to today's handlers. With one process per overlay, each process gets the one state for its guid. `CustomJs` is new: a `UserScript`. |
| `GoBack`, `GoForward`, `Reload` | `WebView::go_back` / `go_forward` / `reload`. |
| `UrlChangedMessage` (url, title, favicon) | From the `WebViewDelegate` URL, title and favicon notifications. |
| `UpdateTextureMessage` (one handle) and `UI/ImGuiSharedTexture.cs` | Keep our appended `FrameBufferMessage` (three handles + frame channel) and `FrameSource.cs` instead. |
| `UI/Windows/OverlayWindow.cs` (a Dalamud `Window`) | Receives the hooks `Overlay.Servo.cs` gives `Overlay.cs` today: renderer events queue, resize handshake, visibility, focus, select popups, JS dialogs. Size now goes out through `SyncOverlays`, so the resize handshake keys on that. |
| `UI/Windows/BrowserWindow.cs` (tabs) | Every tab is a guid the renderer must host: with one process per overlay, one process per tab. |
| `Services/IpcService.cs` (other plugins drive overlays) | Engine-independent; works once the above does. |
| `Services/DependencyManager.cs`, `UI/Windows/DependencyWindow.cs` (CEF download) | Drop, as today. |
| `Configuration.cs` versions and migrates (v0 = today's `Inlays` -> v1 `Overlays`) | Our first-start import of the official plugin's `Browsingway.json` must run before `Migrate()`, so 1.x and 2.x configs both come through. |

## Carried over as they are

Rust renderer (`Browsingway.Renderer/`), `FrameSource.cs`, the renderer copy and
`d3dcompiler_47.dll` in `DalamudPackager.targets` / the csproj, `DpiScaleForWindow` (2.x moved
`NativeMethods.cs` to `Interop/`), `/bws`, the release and sync workflows, and the schema rule:
upstream's `.fbs` lines stay untouched, ours are added (`protocol/build.rs` adapts `bit_flags`).
