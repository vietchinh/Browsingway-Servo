//! Named shared memory holding the frame channel's header.
//!
//! A pagefile-backed file mapping object (`CreateFileMappingW`) whose name the plugin opens
//! with `MemoryMappedFile.OpenExisting`. Both processes only touch it through atomic words,
//! so neither ever holds a plain reference to memory the other one writes.

use std::io;
use std::sync::atomic::AtomicU32;

/// Size of every mapping: 16 atomic words.
pub const HEADER_BYTES: usize = 64;

pub struct SharedMemory {
    name: String,
    mapping: imp::Mapping,
}

impl SharedMemory {
    /// Creates a new, zero-filled mapping. Fails if `name` already exists.
    pub fn create(name: &str) -> io::Result<Self> {
        Ok(Self { name: name.to_owned(), mapping: imp::Mapping::create(name, HEADER_BYTES)? })
    }

    /// Opens an existing mapping created by another process (or by [`Self::create`]).
    pub fn open(name: &str) -> io::Result<Self> {
        Ok(Self { name: name.to_owned(), mapping: imp::Mapping::open(name, HEADER_BYTES)? })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The 16 words, shared with the other process.
    pub fn words(&self) -> &[AtomicU32] {
        // SAFETY: the view is page-aligned, HEADER_BYTES long and lives as long as `self`;
        // AtomicU32 has the layout of u32, and atomics are the only access either process makes.
        unsafe { std::slice::from_raw_parts(self.mapping.ptr() as *const AtomicU32, HEADER_BYTES / 4) }
    }
}

mod imp {
    use std::io;

    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW,
        PAGE_READWRITE, UnmapViewOfFile,
    };
    use windows::core::HSTRING;

    pub struct Mapping {
        handle: HANDLE,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
    }

    impl Mapping {
        pub fn create(name: &str, len: usize) -> io::Result<Self> {
            let size = len as u64;
            let name = HSTRING::from(name);
            // SAFETY: plain Win32 calls with valid arguments; the handle is owned by `Mapping`.
            unsafe {
                let handle =
                    CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, (size >> 32) as u32, size as u32, &name)
                        .map_err(io::Error::other)?;
                // Read right after the call: CreateFileMappingW succeeds on an existing name.
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(handle);
                    return Err(io::Error::new(io::ErrorKind::AlreadyExists, name.to_string()));
                }
                Self::map(handle, len)
            }
        }

        pub fn open(name: &str, len: usize) -> io::Result<Self> {
            // SAFETY: as above.
            unsafe {
                let handle =
                    OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, &HSTRING::from(name)).map_err(io::Error::other)?;
                Self::map(handle, len)
            }
        }

        unsafe fn map(handle: HANDLE, len: usize) -> io::Result<Self> {
            // SAFETY: `handle` is a valid file mapping handle owned by the caller.
            let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, len) };
            if view.Value.is_null() {
                let error = io::Error::last_os_error();
                // SAFETY: closing the handle we own.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(error);
            }
            Ok(Self { handle, view })
        }

        pub fn ptr(&self) -> *mut u8 {
            self.view.Value as *mut u8
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: view and handle were created by `map` and are released exactly once.
            unsafe {
                let _ = UnmapViewOfFile(self.view);
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

    fn unique_name() -> String {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        format!("bw-shm-test-{}-{nanos}", std::process::id())
    }

    #[test]
    fn words_are_shared_between_mappings() {
        let name = unique_name();
        let writer = SharedMemory::create(&name).unwrap();
        let reader = SharedMemory::open(&name).unwrap();
        writer.words()[1].store(0x1234, Ordering::Release);
        assert_eq!(reader.words()[1].load(Ordering::Acquire), 0x1234);
        assert_eq!(reader.words().len(), HEADER_BYTES / 4);
    }

    #[test]
    fn create_refuses_existing_names() {
        let name = unique_name();
        let _first = SharedMemory::create(&name).unwrap();
        assert_eq!(SharedMemory::create(&name).err().map(|e| e.kind()), Some(std::io::ErrorKind::AlreadyExists));
    }

    #[test]
    fn open_fails_for_unknown_names() {
        assert!(SharedMemory::open(&unique_name()).is_err());
    }
}
