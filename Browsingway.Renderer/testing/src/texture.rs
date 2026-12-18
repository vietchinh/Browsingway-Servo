//! Reads the renderer's shared frame textures back to the CPU, opening them by handle from a
//! second D3D11 device the way the plugin does from the game's device.

use std::ffi::c_void;

use windows::Win32::Foundation::{HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};

pub struct SharedTextureReader {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

impl SharedTextureReader {
    pub fn new() -> Result<Self, String> {
        let (mut device, mut context) = (None, None);
        // SAFETY: all pointers are valid for the duration of the call.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
        Ok(Self {
            device: device.ok_or("D3D11CreateDevice returned no device")?,
            context: context.ok_or("D3D11CreateDevice returned no context")?,
        })
    }

    /// (width, height, RGBA rows as stored in the texture).
    pub fn read(&self, handle: u64) -> Result<(u32, u32, Vec<u8>), String> {
        let texture = self.open(handle)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture and out pointer.
        unsafe { texture.GetDesc(&mut desc) };
        let staging = self.staging_copy(&texture, desc)?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: a CPU-readable staging texture of this device; unmapped below.
        unsafe { self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.map_err(|e| format!("Map: {e}"))?;
        let row = desc.Width as usize * 4;
        // SAFETY: while mapped, pData holds Height rows of RowPitch bytes each.
        let pixels = (0..desc.Height as usize)
            .flat_map(|y| unsafe { std::slice::from_raw_parts((mapped.pData as *const u8).add(y * mapped.RowPitch as usize), row) })
            .copied()
            .collect();
        // SAFETY: mapped above.
        unsafe { self.context.Unmap(&staging, 0) };
        Ok((desc.Width, desc.Height, pixels))
    }

    fn open(&self, handle: u64) -> Result<ID3D11Texture2D, String> {
        let mut opened: Option<ID3D11Texture2D> = None;
        // SAFETY: `handle` is a live legacy shared handle; `opened` receives an owned reference.
        unsafe { self.device.OpenSharedResource(HANDLE(handle as usize as *mut c_void), &mut opened) }
            .map_err(|e| format!("OpenSharedResource: {e}"))?;
        opened.ok_or_else(|| "OpenSharedResource returned nothing".to_owned())
    }

    fn staging_copy(&self, texture: &ID3D11Texture2D, desc: D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: valid descriptor and out pointer.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut staging)) }.map_err(|e| format!("staging texture: {e}"))?;
        let staging = staging.ok_or("CreateTexture2D returned no texture")?;
        // SAFETY: same size and format, both on this device.
        unsafe { self.context.CopyResource(&staging, texture) };
        Ok(staging)
    }
}
