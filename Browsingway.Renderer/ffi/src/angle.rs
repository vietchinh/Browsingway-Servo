//! D3D11 + ANGLE: GLES rendering directly into D3D11 textures.
//!
//! [`AngleDevice::new`] creates a D3D11 device on the game's adapter (matched by LUID)
//! and an EGL display on *that* device (`EGL_ANGLE_device_d3d` + `EGL_EXT_platform_device`),
//! so every [`RenderTarget`] is a plain `ID3D11Texture2D` that ANGLE renders into through
//! an EGL pbuffer (`EGL_ANGLE_d3d_texture_client_buffer`). Targets are created with
//! `D3D11_RESOURCE_MISC_SHARED`; the plugin opens their legacy DXGI handle with
//! `ID3D11Device::OpenSharedResource` (zero copies).
//!
//! libEGL.dll/libGLESv2.dll are ANGLE built by the `mozangle` crate (Servo's `no-wgl`
//! feature) and shipped next to the executable. EGL is called through mozangle's generated
//! bindings, so the executable imports libEGL.dll (found in its own directory first).

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

pub struct AngleDevice {
    inner: imp::Device,
}

pub struct RenderTarget {
    inner: imp::Target,
}

impl AngleDevice {
    /// `adapter_luid` is `(HighPart, LowPart)` of the game's DXGI adapter; `None` or an
    /// unknown LUID selects the default adapter. `shader_cache` is a directory where ANGLE keeps
    /// compiled programs across runs (one per process; later calls keep the first directory).
    pub fn new(adapter_luid: Option<(i32, u32)>, shader_cache: Option<PathBuf>) -> Result<Self, String> {
        if let Some(dir) = shader_cache {
            let _ = imp::SHADER_CACHE.set(dir);
        }
        imp::Device::new(adapter_luid).map(|inner| Self { inner })
    }

    /// Human readable adapter name, for logs.
    pub fn adapter_name(&self) -> &str {
        self.inner.adapter_name()
    }

    /// GL function tables for the context (glow for Servo, gleam for everything else).
    pub fn load_gl(&self) -> (Arc<glow::Context>, Rc<dyn gleam::gl::Gl>) {
        self.inner.load_gl()
    }

    pub fn create_target(&self, width: u32, height: u32) -> Result<RenderTarget, String> {
        self.inner.create_target(width, height).map(|inner| RenderTarget { inner })
    }

    /// Binds the context to this thread; GL framebuffer 0 draws into `draw` and reads from `read`.
    pub fn make_current(&self, draw: &RenderTarget, read: &RenderTarget) -> Result<(), String> {
        self.inner.make_current(&draw.inner, &read.inner)
    }

    /// surfman views of this device's EGL display and context, for WebGL: Servo's WebGL thread
    /// renders with its own surfman device, and its frames (shared D3D11 textures) are imported
    /// into this context through these. The context has no surfaces of its own: surfman makes it
    /// current surfaceless and then restores whatever was bound.
    ///
    /// Both live as long as the process (see `create_egl`); surfman never destroys a display or
    /// context it did not create. Call `destroy_context` on the returned context before dropping
    /// it (surfman requires that; for a wrapped context it only forgets it).
    pub fn surfman(&self) -> Result<(surfman::Device, surfman::Context), String> {
        self.inner.surfman()
    }
}

impl RenderTarget {
    /// Legacy DXGI shared handle.
    pub fn shared_handle(&self) -> u64 {
        self.inner.shared_handle
    }
}

mod imp {
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::{Arc, OnceLock};

    use mozangle::egl::ffi::types::{EGLConfig, EGLContext, EGLDisplay, EGLSurface, EGLint};
    use mozangle::egl::ffi::{self as egl};
    use windows::Win32::Foundation::{HMODULE, LUID};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_RESOURCE_MISC_SHARED, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice,
        ID3D11Device, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIResource};
    use windows::core::Interface;

    /// The EGL objects of the renderer's one device. They live for the rest of the process.
    #[derive(Clone, Copy)]
    struct Egl {
        display: EGLDisplay,
        config: EGLConfig,
        context: EGLContext,
    }

    pub struct Device {
        egl: Egl,
        device: ID3D11Device,
        adapter_name: String,
    }

    pub struct Target {
        display: EGLDisplay,
        surface: EGLSurface,
        // Keeps the texture alive for as long as the pbuffer (and the plugin's view) need it.
        _texture: ID3D11Texture2D,
        pub shared_handle: u64,
    }

    impl Drop for Target {
        fn drop(&mut self) {
            // SAFETY: the surface was created on this display and is destroyed exactly once.
            unsafe {
                egl::DestroySurface(self.display, self.surface);
            }
        }
    }

    /// An EGL extension function that mozangle has no binding for, resolved at run time.
    ///
    /// # Safety
    /// `F` must be the function's exact `extern "system"` signature.
    unsafe fn extension<F: Copy>(name: &str) -> Result<F, String> {
        const { assert!(size_of::<F>() == size_of::<*const c_void>()) };
        let function = mozangle::egl::get_proc_address(name);
        if function.is_null() {
            return Err(format!("libEGL.dll lacks {name}"));
        }
        // SAFETY: a non-null function pointer of the signature `F` (caller).
        Ok(unsafe { std::mem::transmute_copy::<*const c_void, F>(&function) })
    }

    /// `what failed: <EGL error>`.
    fn egl_failure(what: &str) -> String {
        // SAFETY: no preconditions.
        format!("{what} failed: 0x{:x}", unsafe { egl::GetError() })
    }

    /// Directory of ANGLE's persistent program cache (`EGL_ANDROID_blob_cache`), if any.
    pub static SHADER_CACHE: OnceLock<PathBuf> = OnceLock::new();

    /// The `len` bytes at `ptr`; `None` for a null pointer or an empty or negative length
    /// (`from_raw_parts` needs a non-null pointer even for zero bytes).
    ///
    /// # Safety
    /// A non-null `ptr` must be valid for reads of `len` bytes for the returned lifetime.
    unsafe fn ffi_bytes<'a>(ptr: *const c_void, len: isize) -> Option<&'a [u8]> {
        let len = usize::try_from(len).ok().filter(|&len| len > 0)?;
        // SAFETY: non-null and valid for `len` bytes (caller).
        (!ptr.is_null()).then(|| unsafe { std::slice::from_raw_parts(ptr as *const u8, len) })
    }

    fn blob_path(key: &[u8]) -> Option<PathBuf> {
        let dir = SHADER_CACHE.get()?;
        Some(dir.join(key.iter().map(|b| format!("{b:02x}")).collect::<String>()))
    }

    // ANGLE calls the two callbacks below through C, one at a time (BlobCache holds a mutex).
    // A panic must not reach that boundary (it would abort the renderer): each body runs inside
    // catch_unwind, and any failure only costs a shader recompile.

    /// Stores a compiled program. Several renderer processes share the directory: write a
    /// temporary file and rename it, so readers never see a partial blob.
    extern "C" fn blob_set(key: *const c_void, key_size: isize, value: *const c_void, value_size: isize) {
        let _ = std::panic::catch_unwind(|| {
            // SAFETY: ANGLE passes key and value buffers of the given sizes for the duration of the call.
            let (Some(key), Some(value)) = (unsafe { ffi_bytes(key, key_size) }, unsafe { ffi_bytes(value, value_size) })
            else {
                return;
            };
            if let Some(path) = blob_path(key) {
                store_blob(&path, value);
            }
        });
    }

    fn store_blob(path: &std::path::Path, value: &[u8]) {
        let partial = path.with_extension(format!("{}.part", std::process::id()));
        if std::fs::write(&partial, value).is_err() || std::fs::rename(&partial, path).is_err() {
            let _ = std::fs::remove_file(&partial);
        }
    }

    /// Returns the stored blob's size and copies it when `value_size` is large enough (ANGLE
    /// first asks with size 0, then checks the size did not change). 0 means "not cached".
    extern "C" fn blob_get(key: *const c_void, key_size: isize, value: *mut c_void, value_size: isize) -> isize {
        std::panic::catch_unwind(|| {
            // SAFETY: ANGLE passes a key of `key_size` bytes for the duration of the call.
            let blob = unsafe { ffi_bytes(key, key_size) }.and_then(blob_path).and_then(|path| std::fs::read(path).ok());
            let Some(blob) = blob else { return 0 };
            if !value.is_null() && usize::try_from(value_size).is_ok_and(|size| size >= blob.len()) {
                // SAFETY: ANGLE's buffer holds `value_size` >= blob.len() bytes.
                unsafe { std::ptr::copy_nonoverlapping(blob.as_ptr(), value as *mut u8, blob.len()) };
            }
            isize::try_from(blob.len()).unwrap_or(0)
        })
        .unwrap_or(0)
    }

    impl Device {
        pub fn new(adapter_luid: Option<(i32, u32)>) -> Result<Self, String> {
            let (device, adapter_name) = create_d3d11_device(adapter_luid)?;
            let egl = create_egl(&device)?;
            Ok(Self { egl, device, adapter_name })
        }

        pub fn adapter_name(&self) -> &str {
            &self.adapter_name
        }

        pub fn load_gl(&self) -> (Arc<glow::Context>, Rc<dyn gleam::gl::Gl>) {
            // ANGLE's eglGetProcAddress returns core GLES functions too (EGL_KHR_get_all_proc_addresses).
            // SAFETY: the loader returns ANGLE's GLES entry points for the current context.
            let glow = unsafe { glow::Context::from_loader_function(mozangle::egl::get_proc_address) };
            // SAFETY: as above.
            let gleam = unsafe { gleam::gl::GlesFns::load_with(mozangle::egl::get_proc_address) };
            (Arc::new(glow), gleam)
        }

        pub fn create_target(&self, width: u32, height: u32) -> Result<Target, String> {
            let texture = create_shared_texture(&self.device, width, height)?;
            let shared_handle = shared_handle(&texture)?;

            let attribs = [egl::NONE as EGLint];
            // SAFETY: the texture belongs to the device the display was created on; ANGLE
            // takes its own reference.
            let surface = unsafe {
                egl::CreatePbufferFromClientBuffer(
                    self.egl.display,
                    egl::D3D_TEXTURE_ANGLE,
                    texture.as_raw(),
                    self.egl.config,
                    attribs.as_ptr(),
                )
            };
            if surface.is_null() {
                return Err(egl_failure("eglCreatePbufferFromClientBuffer"));
            }
            Ok(Target { display: self.egl.display, surface, _texture: texture, shared_handle })
        }

        pub fn make_current(&self, draw: &Target, read: &Target) -> Result<(), String> {
            // SAFETY: both surfaces and the context belong to this display.
            let ok = unsafe { egl::MakeCurrent(self.egl.display, draw.surface, read.surface, self.egl.context) };
            if ok == egl::FALSE { Err(egl_failure("eglMakeCurrent")) } else { Ok(()) }
        }

        pub fn surfman(&self) -> Result<(surfman::Device, surfman::Context), String> {
            let connection = surfman::Connection::new().map_err(|e| format!("surfman connection: {e:?}"))?;
            // SAFETY: the display stays initialised for the rest of the process (create_egl never
            // tears it down) and surfman does not terminate displays it did not create.
            let device = unsafe { connection.create_device_from_egl_display(self.egl.display as _) }
                .map_err(|e| format!("surfman device: {e:?}"))?;
            let native = surfman::default::context::NativeContext {
                egl_context: self.egl.context as _,
                egl_read_surface: std::ptr::null(),
                egl_draw_surface: std::ptr::null(),
            };
            // SAFETY: the context belongs to this display and lives for the rest of the process.
            let context = unsafe { device.create_context_from_native_context(native) }
                .map_err(|e| format!("surfman context: {e:?}"))?;
            Ok((device, context))
        }
    }

    fn create_shared_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width.max(1),
            Height: height.max(1),
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: valid descriptor and out pointer.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| format!("CreateTexture2D({width}x{height}): {e}"))?;
        texture.ok_or_else(|| "CreateTexture2D returned no texture".to_owned())
    }

    fn shared_handle(texture: &ID3D11Texture2D) -> Result<u64, String> {
        let resource: IDXGIResource = texture.cast().map_err(|e| format!("IDXGIResource: {e}"))?;
        // SAFETY: the texture was created with D3D11_RESOURCE_MISC_SHARED.
        let handle = unsafe { resource.GetSharedHandle() }.map_err(|e| format!("GetSharedHandle: {e}"))?;
        Ok(handle.0 as u64)
    }

    fn create_d3d11_device(adapter_luid: Option<(i32, u32)>) -> Result<(ID3D11Device, String), String> {
        let adapter = adapter_luid.and_then(find_adapter);
        let name = adapter
            .as_ref()
            // SAFETY: valid adapter.
            .and_then(|a| unsafe { a.GetDesc1() }.ok())
            .map(|d| String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_owned())
            .unwrap_or_else(|| "default adapter".to_owned());
        let levels: [D3D_FEATURE_LEVEL; 4] =
            [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
        let driver = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
        let adapter: Option<IDXGIAdapter> = adapter.and_then(|a| a.cast().ok());
        let mut device = None;
        // SAFETY: all pointers are valid for the duration of the call.
        unsafe {
            D3D11CreateDevice(
                adapter.as_ref(),
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        }
        .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
        Ok((device.ok_or("D3D11CreateDevice returned no device")?, name))
    }

    fn find_adapter((high, low): (i32, u32)) -> Option<IDXGIAdapter1> {
        // SAFETY: standard DXGI enumeration.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            (0..)
                .map_while(|i| factory.EnumAdapters1(i).ok())
                .find(|adapter| {
                    adapter.GetDesc1().is_ok_and(|d| {
                        let LUID { LowPart, HighPart } = d.AdapterLuid;
                        LowPart == low && HighPart == high
                    })
                })
        }
    }

    type BlobSet = extern "C" fn(*const c_void, isize, *const c_void, isize);
    type BlobGet = extern "C" fn(*const c_void, isize, *mut c_void, isize) -> isize;
    type SetBlobCacheFuncs = unsafe extern "system" fn(EGLDisplay, BlobSet, BlobGet);
    type CreateDeviceAngle = unsafe extern "system" fn(EGLint, *mut c_void, *const isize) -> *mut c_void;

    /// Lets ANGLE keep compiled programs on disk, so later starts skip HLSL compilation.
    /// Optional: without the extension or the directory, ANGLE simply compiles again.
    fn register_blob_cache(display: EGLDisplay, dir: &Path) {
        // SAFETY: the signature of eglSetBlobCacheFuncsANDROID (EGL_ANDROID_blob_cache).
        let set_funcs = unsafe { extension::<SetBlobCacheFuncs>("eglSetBlobCacheFuncsANDROID") };
        match (set_funcs, std::fs::create_dir_all(dir)) {
            // SAFETY: valid display; the callbacks live for the whole process.
            (Ok(set_funcs), Ok(())) => unsafe { set_funcs(display, blob_set, blob_get) },
            (Err(error), _) => log::info!("no ANGLE shader cache: {error}"),
            (_, Err(error)) => log::info!("no ANGLE shader cache in {}: {error}", dir.display()),
        }
    }

    /// The EGL display, config and context on `device`. They live for the rest of the process:
    /// there is one device per renderer process.
    fn create_egl(device: &ID3D11Device) -> Result<Egl, String> {
        // SAFETY: the signature of eglCreateDeviceANGLE (EGL_ANGLE_device_creation).
        let create_device = unsafe { extension::<CreateDeviceAngle>("eglCreateDeviceANGLE") }?;

        // SAFETY: EGL calls with valid arguments; failures are checked after each call.
        unsafe {
            let egl_device = create_device(egl::D3D11_DEVICE_ANGLE as EGLint, device.as_raw(), std::ptr::null());
            if egl_device.is_null() {
                return Err(egl_failure("eglCreateDeviceANGLE"));
            }
            let display = egl::GetPlatformDisplayEXT(egl::PLATFORM_DEVICE_EXT, egl_device, std::ptr::null());
            let (mut major, mut minor) = (0, 0);
            if display.is_null() || egl::Initialize(display, &mut major, &mut minor) == egl::FALSE {
                return Err(egl_failure("EGL display initialisation"));
            }
            if egl::BindAPI(egl::OPENGL_ES_API) == egl::FALSE {
                return Err(egl_failure("eglBindAPI(GLES)"));
            }
            if let Some(dir) = SHADER_CACHE.get() {
                register_blob_cache(display, dir);
            }

            let config_attribs = [
                egl::RED_SIZE, 8, egl::GREEN_SIZE, 8, egl::BLUE_SIZE, 8, egl::ALPHA_SIZE, 8,
                egl::DEPTH_SIZE, 24, egl::STENCIL_SIZE, 8,
                egl::SURFACE_TYPE, egl::PBUFFER_BIT,
                egl::RENDERABLE_TYPE, egl::OPENGL_ES3_BIT,
                egl::NONE,
            ]
            .map(|value| value as EGLint);
            let mut config = std::ptr::null();
            let mut count = 0;
            if egl::ChooseConfig(display, config_attribs.as_ptr(), &mut config, 1, &mut count) == egl::FALSE || count == 0 {
                return Err(egl_failure("eglChooseConfig"));
            }
            let context_attribs = [egl::CONTEXT_CLIENT_VERSION as EGLint, 3, egl::NONE as EGLint];
            let context = egl::CreateContext(display, config, std::ptr::null(), context_attribs.as_ptr());
            if context.is_null() {
                return Err(egl_failure("eglCreateContext"));
            }
            log::info!("ANGLE EGL {major}.{minor} on D3D11 device ready");
            Ok(Egl { display, config, context })
        }
    }
}
