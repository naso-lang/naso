//! Buffer Registry - Register user buffers once, reference by index
//!
//! Avoids passing raw pointers across FFI boundary. Buffers are pinned
//! and referenced by a stable index (u32).
//!
//! Uses raw pointers with manual Send/Sync implementation since we only
//! access buffers from the epoll thread and Naso FFI thread in a controlled way.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

/// A registered buffer with its metadata
struct RegisteredBuffer {
    /// Raw pointer to the buffer
    ptr: *mut u8,
    /// Length of the buffer
    len: usize,
    /// Reference count (for potential future sharing)
    ref_count: u32,
}

// SAFETY: We only access buffers from controlled threads (epoll thread and FFI)
// The buffer registry is protected by a Mutex, and raw pointers are only
// dereferenced when we know the buffer is valid and not being modified elsewhere.
unsafe impl Send for RegisteredBuffer {}
unsafe impl Sync for RegisteredBuffer {}

/// Global buffer registry
static BUFFER_REGISTRY: OnceLock<Mutex<BufferRegistry>> = OnceLock::new();

/// Buffer registry for managing user buffers
struct BufferRegistry {
    buffers: HashMap<u32, RegisteredBuffer>,
    next_id: AtomicU32,
}

impl BufferRegistry {
    fn new() -> Self {
        Self {
            buffers: HashMap::new(),
            next_id: AtomicU32::new(1), // Start at 1, 0 = invalid
        }
    }

    /// Register a new buffer and return its index
    fn register(&mut self, ptr: *mut u8, len: usize) -> u32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.buffers.insert(
            id,
            RegisteredBuffer {
                ptr,
                len,
                ref_count: 1,
            },
        );
        id
    }

    /// Get a buffer by index
    fn get(&self, id: u32) -> Option<&RegisteredBuffer> {
        self.buffers.get(&id)
    }

    /// Get a mutable buffer by index
    fn get_mut(&mut self, id: u32) -> Option<&mut RegisteredBuffer> {
        self.buffers.get_mut(&id)
    }

    /// Unregister a buffer (decrement ref count, remove if zero)
    fn unregister(&mut self, id: u32) -> bool {
        if let Some(buf) = self.buffers.get_mut(&id) {
            buf.ref_count = buf.ref_count.saturating_sub(1);
            if buf.ref_count == 0 {
                self.buffers.remove(&id);
                return true;
            }
        }
        false
    }
}

/// Get the global buffer registry
fn registry() -> &'static Mutex<BufferRegistry> {
    BUFFER_REGISTRY.get_or_init(|| Mutex::new(BufferRegistry::new()))
}

/// Register a buffer and return its index
///
/// Returns 0 on failure (null pointer or zero length).
pub fn register_buffer(ptr: *mut u8, len: usize) -> u32 {
    if ptr.is_null() || len == 0 {
        return 0;
    }
    let mut reg = registry().lock().unwrap();
    reg.register(ptr, len)
}

/// Get a buffer by index
pub fn get_buffer(id: u32) -> Option<(*mut u8, usize)> {
    let reg = registry().lock().unwrap();
    reg.get(id).map(|b| (b.ptr, b.len))
}

/// Get a mutable buffer slice by index
pub fn get_buffer_mut(id: u32) -> Option<&'static mut [u8]> {
    let mut reg = registry().lock().unwrap();
    reg.get_mut(id)
        .map(|b| unsafe { std::slice::from_raw_parts_mut(b.ptr, b.len) })
}

/// Unregister a buffer
pub fn unregister_buffer(id: u32) -> bool {
    let mut reg = registry().lock().unwrap();
    reg.unregister(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_buffer_registry() {
        let mut buf = vec![0u8; 1024];
        let id = register_buffer(buf.as_mut_ptr(), buf.len());
        assert_ne!(id, 0);

        let (ptr, len) = get_buffer(id).unwrap();
        assert_eq!(ptr, buf.as_mut_ptr());
        assert_eq!(len, buf.len());

        let slice = get_buffer_mut(id).unwrap();
        slice[0] = 42;
        assert_eq!(buf[0], 42);

        assert!(unregister_buffer(id));
        assert!(get_buffer(id).is_none());
    }
}
