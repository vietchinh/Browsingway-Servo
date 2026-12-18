//! The only crate of the Browsingway renderer that contains `unsafe` code.
//!
//! Everything else (`browsingway-renderer`, `bw-protocol`) is `#![deny(unsafe_code)]`.
//! This crate wraps the OS and GPU APIs the renderer needs behind small safe types:
//!
//! * [`shm`]: named shared memory (a Windows file mapping) used for frame channels.
//! * [`angle`]: a D3D11 device on the game's adapter plus an ANGLE (EGL/GLES) context that
//!   renders straight into shared D3D11 textures.
#![cfg(windows)]

pub mod angle;
pub mod shm;
