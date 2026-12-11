//! FFI bindings for Naso Async Runtime
//!
//! These functions are called from Naso code via the naso-ffi crate.

use std::sync::{Arc, OnceLock};

use crate::buffer_registry::{get_buffer_mut, register_buffer};
use crate::runtime::{
    associate_fd_with_worker, get_global, get_worker_completions, init_async_runtime,
    push_worker_completion,
};

/// Global runtime handle for FFI
static FFI_RUNTIME: OnceLock<Arc<crate::runtime::AsyncRuntime>> = OnceLock::new();

/// Initialize the async runtime for FFI
///
/// Returns 1 on success, 0 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn naso_async_runtime_init_v2() -> u64 {
    match init_async_runtime() {
        Ok(()) => {
            // Get the initialized runtime
            if let Some(ref rt) = get_global() {
                // Store in FFI_RUNTIME for direct access
                let _ = FFI_RUNTIME.set(rt.clone());
            }
            1
        }
        Err(e) => {
            eprintln!("naso_async_runtime_init_v2 failed: {:?}", e);
            0
        }
    }
}

/// Submit an async read operation
///
/// Returns 1 if submitted (pending), 0 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn naso_read_async_v2(fd: u64, buf_ptr: *mut u8, len: usize, user_data: u64) -> u64 {
    eprintln!(
        "[FFI] naso_read_async_v2 fd={} len={} user_data={}",
        fd, len, user_data
    );
    // Initialize runtime if not already done
    let _ = naso_async_runtime_init_v2();

    let rt = match FFI_RUNTIME.get() {
        Some(rt) => rt.clone(),
        None => return 0,
    };

    if buf_ptr.is_null() || len == 0 {
        return 0;
    }

    // Register buffer
    let buf_idx = register_buffer(buf_ptr, len);
    if buf_idx == 0 {
        return 0;
    }

    // Associate fd with current worker
    associate_fd_with_worker(fd);

    // Submit read
    let submitted = rt.submit_read(fd, buf_idx, len as u32, user_data);
    if submitted {
        1 // pending
    } else {
        0 // failed
    }
}

/// Submit an async write operation
///
/// Returns 1 if submitted (pending), 0 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn naso_write_async_v2(
    fd: u64,
    buf_ptr: *const u8,
    len: usize,
    user_data: u64,
) -> u64 {
    eprintln!(
        "[FFI] naso_write_async_v2 fd={} len={} user_data={}",
        fd, len, user_data
    );
    // Initialize runtime if not already done
    let _ = naso_async_runtime_init_v2();

    let rt = match FFI_RUNTIME.get() {
        Some(rt) => rt.clone(),
        None => return 0,
    };

    if buf_ptr.is_null() || len == 0 {
        return 0;
    }

    // Register buffer (cast away const for registry)
    let buf_idx = register_buffer(buf_ptr as *mut u8, len);
    if buf_idx == 0 {
        return 0;
    }

    // Associate fd with current worker
    associate_fd_with_worker(fd);

    // Submit write
    let submitted = rt.submit_write(fd, buf_idx, len as u32, user_data);
    if submitted {
        1 // pending
    } else {
        0 // failed
    }
}

/// Submit an async accept operation
///
/// Returns 1 if submitted (pending), 0 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn naso_accept_async_v2(listener_fd: u64, user_data: u64) -> u64 {
    // Initialize runtime if not already done
    let _ = naso_async_runtime_init_v2();

    let rt = match FFI_RUNTIME.get() {
        Some(rt) => rt.clone(),
        None => return 0,
    };

    match rt.submit_accept(listener_fd, user_data) {
        Ok(()) => 1, // pending
        Err(_) => 0, // failed
    }
}

/// Submit an async close operation
///
/// Returns 1 if submitted (pending), 0 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn naso_close_async_v2(fd: u64, user_data: u64) -> u64 {
    // Initialize runtime if not already done
    let _ = naso_async_runtime_init_v2();

    let rt = match FFI_RUNTIME.get() {
        Some(rt) => rt.clone(),
        None => return 0,
    };

    let submitted = rt.submit_close(fd, user_data);
    if submitted {
        1 // pending
    } else {
        0 // failed
    }
}

/// Yield to the async runtime - process completions
///
/// This is the hot path - no mutex, just atomic ring buffer reads.
/// Returns the number of completions processed.
#[unsafe(no_mangle)]
pub extern "C" fn naso_yield_v2() -> u64 {
    eprintln!("[FFI] naso_yield_v2 called");
    let rt = match FFI_RUNTIME.get() {
        Some(rt) => rt.clone(),
        None => return 0,
    };

    // Use thread-local completion queue (no mutex!)
    let completions = get_worker_completions();

    rt.poll_worker_completions(|comp| {
        // Push to thread-local queue
        push_worker_completion(comp);
    });

    eprintln!(
        "[FFI] naso_yield_v2 processed {} completions",
        completions.len()
    );
    completions.len() as u64
}

/// Get the result of the last completion for a given fd
///
/// Returns:
/// - For read: bytes read (>=0), or -1 on error/EOF
/// - For write: bytes written (>=0), or -1 on error
/// - For accept: new fd (>0), or -1 on error
/// - 0 if no completion available
#[unsafe(no_mangle)]
pub extern "C" fn naso_get_completion_result_v2(fd: u64) -> i64 {
    eprintln!("[FFI] naso_get_completion_result_v2 fd={}", fd);
    let mut completions = get_worker_completions();
    for i in (0..completions.len()).rev() {
        if completions[i].user_data == fd
            || (completions[i].flags == 1 && completions[i].user_data == fd)
        {
            let result = completions[i].result as i64;
            eprintln!(
                "[FFI] naso_get_completion_result_v2 found result={}, removing completion",
                result
            );
            completions.remove(i);
            return result;
        }
    }
    0
}

/// Get the new fd from an accept completion
///
/// Returns the new stream fd, or 0 if no accept completion for this listener.
#[unsafe(no_mangle)]
pub extern "C" fn naso_get_accept_fd_v2(listener_fd: u64) -> u64 {
    eprintln!("[FFI] naso_get_accept_fd_v2 listener_fd={}", listener_fd);
    let mut completions = get_worker_completions();
    for i in (0..completions.len()).rev() {
        if completions[i].flags == 1
            && completions[i].user_data == listener_fd
            && completions[i].result > 0
        {
            let result = completions[i].result as u64;
            eprintln!(
                "[FFI] naso_get_accept_fd_v2 found fd={}, removing completion",
                result
            );
            completions.remove(i);
            return result;
        }
    }
    0
}

/// Check if a read completion is available for fd
///
/// Returns bytes read (>0), 0 for EOF/no completion, or -1 on error.
#[unsafe(no_mangle)]
pub extern "C" fn naso_check_read_completion_v2(fd: u64) -> i64 {
    eprintln!("[FFI] naso_check_read_completion_v2 fd={}", fd);
    let mut completions = get_worker_completions();
    for i in (0..completions.len()).rev() {
        if completions[i].user_data == fd && completions[i].flags == 0 {
            let result = completions[i].result as i64;
            eprintln!(
                "[FFI] naso_check_read_completion_v2 found result={}, removing completion",
                result
            );
            completions.remove(i);
            return result;
        }
    }
    0 // No completion available yet
}

/// Check if a write completion is available for fd
///
/// Returns bytes written (>0), 0 for no completion, or -1 on error.
#[unsafe(no_mangle)]
pub extern "C" fn naso_check_write_completion_v2(fd: u64) -> i64 {
    eprintln!("[FFI] naso_check_write_completion_v2 fd={}", fd);
    let mut completions = get_worker_completions();
    for i in (0..completions.len()).rev() {
        if completions[i].user_data == fd && completions[i].flags == 0 {
            let result = completions[i].result as i64;
            eprintln!(
                "[FFI] naso_check_write_completion_v2 found result={}, removing completion",
                result
            );
            completions.remove(i);
            return result;
        }
    }
    0 // No completion available yet
}

/// Check if an accept completion is available for listener fd
///
/// Returns new stream fd (>0), or 0 if no completion.
#[unsafe(no_mangle)]
pub extern "C" fn naso_check_accept_completion_v2(listener_fd: u64) -> u64 {
    naso_get_accept_fd_v2(listener_fd)
}

/// Register a buffer for async I/O (alternative to automatic registration)
///
/// Returns buffer index (>0) or 0 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn naso_register_buffer_v2(buf_ptr: *mut u8, len: usize) -> u32 {
    register_buffer(buf_ptr, len)
}

/// Get a mutable buffer slice by index
///
/// Returns pointer to buffer data, or null if invalid index.
///
/// # Safety
///
/// The caller must ensure `out_len` is either null or a valid pointer to a `usize`
/// that can be written to. The returned pointer is valid only while the buffer
/// remains in the buffer pool and is not freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn naso_get_buffer_mut_v2(buf_idx: u32, out_len: *mut usize) -> *mut u8 {
    if let Some(slice) = get_buffer_mut(buf_idx) {
        if !out_len.is_null() {
            unsafe {
                *out_len = slice.len();
            }
        }
        slice.as_mut_ptr()
    } else {
        std::ptr::null_mut()
    }
}

/// Start a dedicated accept thread for a listener (now handled by epoll thread)
///
/// This registers the listener with epoll for accept events.
/// Returns 1 on success, 0 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn naso_start_accept_thread(listener_fd: u64) -> u64 {
    // Initialize runtime if not already done
    let _ = naso_async_runtime_init_v2();
    eprintln!(
        "[FFI] naso_start_accept_thread CALLED for fd={}, calling submit_accept",
        listener_fd
    );

    let rt = match FFI_RUNTIME.get() {
        Some(rt) => rt.clone(),
        None => {
            eprintln!("[FFI] naso_start_accept_thread: FFI_RUNTIME not initialized");
            return 0;
        }
    };

    // Submit accept operation to register listener with epoll
    match rt.submit_accept(listener_fd, listener_fd) {
        Ok(()) => {
            eprintln!("[FFI] naso_start_accept_thread: submit_accept succeeded");
            1
        }
        Err(e) => {
            eprintln!(
                "[FFI] naso_start_accept_thread: submit_accept failed: {:?}",
                e
            );
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ffi_init() {
        assert_eq!(naso_async_runtime_init_v2(), 1);
        // Second call should also succeed
        assert_eq!(naso_async_runtime_init_v2(), 1);
    }

    #[test]
    fn test_register_buffer() {
        let mut buf = vec![0u8; 1024];
        let idx = naso_register_buffer_v2(buf.as_mut_ptr(), buf.len());
        assert_ne!(idx, 0);

        let mut len = 0;
        let ptr = naso_get_buffer_mut_v2(idx, &mut len);
        assert!(!ptr.is_null());
        assert_eq!(len, buf.len());
    }
}
