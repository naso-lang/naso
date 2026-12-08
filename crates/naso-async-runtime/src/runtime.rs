//! Async Runtime - High-level runtime that ties everything together

use std::os::fd::AsRawFd;
use std::sync::{Arc, OnceLock, Mutex};
use std::sync::atomic::{AtomicBool, Ordering, AtomicUsize};
use std::os::fd::OwnedFd;

use crate::ring_buffer::{RingBuffer, SharedRingBuffer};
use crate::epoll_thread::{start_epoll_thread, EpollThreadHandle, Submission, Completion, OpCode, wake_epoll_thread, start_accept_thread, AcceptThreadHandle};
use crate::buffer_registry::{register_buffer, get_buffer_mut};
use crate::completion_queue::CompletionQueue;

/// Global runtime instance
static GLOBAL_RUNTIME: OnceLock<Mutex<Option<Arc<AsyncRuntime>>>> = OnceLock::new();

/// Per-worker completion queue using thread-local storage
thread_local! {
    static WORKER_COMPLETIONS: std::cell::RefCell<Vec<Completion>> = std::cell::RefCell::new(Vec::new());
}

/// Worker ID for current thread
thread_local! {
    static WORKER_ID: std::cell::RefCell<Option<usize>> = std::cell::RefCell::new(None);
}

/// Async runtime state
pub struct AsyncRuntime {
    submissions: SharedRingBuffer<Submission>,
    completions: CompletionQueue,  // Legacy global queue (for accept thread)
    epoll_handle: EpollThreadHandle,
    accept_handles: Mutex<Vec<AcceptThreadHandle>>,
    wake_fd: OwnedFd,
    shutdown: Arc<AtomicBool>,
    /// fd -> worker_id mapping (for routing completions)
    fd_worker_map: Mutex<std::collections::HashMap<u64, usize>>,
    /// Number of workers
    worker_count: AtomicUsize,
}

impl AsyncRuntime {
    /// Create and start a new async runtime
    pub fn new() -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        let submissions = Arc::new(RingBuffer::new(4096));
        let completions = CompletionQueue::new();

        let (epoll_handle, wake_fd) = start_epoll_thread(submissions.clone(), completions.clone());
        let shutdown = Arc::new(AtomicBool::new(false));

        let rt = Arc::new(Self {
            submissions,
            completions,
            epoll_handle,
            accept_handles: Mutex::new(Vec::new()),
            wake_fd,
            shutdown,
            fd_worker_map: Mutex::new(std::collections::HashMap::new()),
            worker_count: AtomicUsize::new(0),
        });

        Ok(rt)
    }

    /// Register the current thread as a worker and get its ID
    pub fn register_worker(&self) -> usize {
        let id = self.worker_count.fetch_add(1, Ordering::AcqRel);
        WORKER_ID.with(|cell| *cell.borrow_mut() = Some(id));
        id
    }

    /// Get current worker's completion queue
    pub fn get_worker_completions() -> Vec<Completion> {
        WORKER_COMPLETIONS.with(|cell| {
            let mut completions = cell.borrow_mut();
            let result = completions.drain(..).collect();
            result
        })
    }

    /// Push a completion to the current worker's queue
    pub fn push_worker_completion(comp: Completion) {
        WORKER_COMPLETIONS.with(|cell| {
            cell.borrow_mut().push(comp);
        });
    }

    /// Associate an fd with the current worker
    pub fn associate_fd_with_worker(&self, fd: u64) {
        let worker_id = WORKER_ID.with(|cell| *cell.borrow());
        if let Some(id) = worker_id {
            self.fd_worker_map.lock().unwrap().insert(fd, id);
        }
    }

    /// Submit a read operation
    pub fn submit_read(&self, fd: u64, buf_idx: u32, len: u32, user_data: u64) -> bool {
        self.associate_fd_with_worker(fd);
        let submission = Submission {
            fd,
            op: OpCode::Read,
            buf_idx,
            len,
            user_data,
        };
        let result = self.submissions.push(submission);
        if result {
            wake_epoll_thread(self.wake_fd.as_raw_fd());
        }
        result
    }

    /// Submit a write operation
    pub fn submit_write(&self, fd: u64, buf_idx: u32, len: u32, user_data: u64) -> bool {
        self.associate_fd_with_worker(fd);
        let submission = Submission {
            fd,
            op: OpCode::Write,
            buf_idx,
            len,
            user_data,
        };
        let result = self.submissions.push(submission);
        if result {
            wake_epoll_thread(self.wake_fd.as_raw_fd());
        }
        result
    }

    /// Submit an accept operation (registers listener with epoll for accept events)
    pub fn submit_accept(&self, fd: u64, user_data: u64) -> Result<(), Box<dyn std::error::Error>> {
        let submission = Submission {
            fd,
            op: OpCode::Accept,
            buf_idx: 0,
            len: 0,
            user_data,
        };
        let result = self.submissions.push(submission);
        if result {
            wake_epoll_thread(self.wake_fd.as_raw_fd());
            Ok(())
        } else {
            Err("Failed to submit accept".into())
        }
    }

    /// Start a dedicated accept thread for a listener (gVisor-compatible)
    /// Uses blocking accept in a separate thread - listener must remain blocking
    pub fn start_accept_thread(&self, listener_fd: u64) -> Result<(), Box<dyn std::error::Error>> {
        eprintln!("[RUNTIME] Starting accept thread for listener fd={}", listener_fd);
        let completions = self.completions.clone();
        let shutdown = self.shutdown.clone();
        let handle = start_accept_thread(listener_fd, completions, shutdown);
        self.accept_handles.lock().unwrap().push(handle);
        Ok(())
    }

    /// Remove fd from worker map
    pub fn remove_fd_mapping(&self, fd: u64) {
        self.fd_worker_map.lock().unwrap().remove(&fd);
    }

    /// Submit a close operation
    pub fn submit_close(&self, fd: u64, user_data: u64) -> bool {
        self.remove_fd_mapping(fd);
        let submission = Submission {
            fd,
            op: OpCode::Close,
            buf_idx: 0,
            len: 0,
            user_data,
        };
        let result = self.submissions.push(submission);
        if result {
            wake_epoll_thread(self.wake_fd.as_raw_fd());
        }
        result
    }

    /// Poll for completions for the current worker
    pub fn poll_worker_completions<F>(&self, mut callback: F) -> usize
    where
        F: FnMut(Completion),
    {
        let mut count = 0;
        // Get completions from current worker's thread-local queue
        let completions = Self::get_worker_completions();
        for comp in completions {
            callback(comp);
            count += 1;
        }
        // Also check global queue for accept completions (for accept thread compat)
        // Accept thread pushes to global queue; we need to move them to thread-local
        let global_comps = self.completions.pop_all();
        for comp in global_comps {
            if comp.flags == 1 {
                // Accept completion - push to thread-local queue
                Self::push_worker_completion(comp);
                count += 1;
            } else {
                // Other completions should already be routed via fd_worker_map
                // But if they ended up here, process them too
                callback(comp);
                count += 1;
            }
        }
        count
    }

    /// Register a buffer and return its index
    pub fn register_buffer(&self, ptr: *mut u8, len: usize) -> u32 {
        register_buffer(ptr, len)
    }

    /// Get a mutable buffer slice by index
    pub fn get_buffer_mut(&self, idx: u32) -> Option<&'static mut [u8]> {
        get_buffer_mut(idx)
    }

    /// Shutdown the runtime
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.epoll_handle.shutdown();
        let handles = self.accept_handles.lock().unwrap();
        for handle in handles.iter() {
            handle.shutdown();
        }
    }
}

impl Drop for AsyncRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Get the global runtime Mutex (initialize if needed)
fn global_runtime_lock() -> &'static Mutex<Option<Arc<AsyncRuntime>>> {
    GLOBAL_RUNTIME.get_or_init(|| Mutex::new(None))
}

/// Initialize the global async runtime
pub fn init_async_runtime() -> Result<(), Box<dyn std::error::Error>> {
    let mut global = global_runtime_lock().lock().unwrap();
    if global.is_none() {
        *global = Some(AsyncRuntime::new()?);
    }
    Ok(())
}

/// Get the global runtime instance
pub fn get_global() -> Option<Arc<AsyncRuntime>> {
    let global = global_runtime_lock().lock().unwrap();
    global.clone()
}

/// Register the current thread as a worker
pub fn register_worker() -> usize {
    let rt = get_global().expect("Runtime not initialized");
    rt.register_worker()
}

/// Associate an fd with the current worker
pub fn associate_fd_with_worker(fd: u64) {
    let rt = get_global().expect("Runtime not initialized");
    rt.associate_fd_with_worker(fd);
}

/// Get worker ID for an fd
pub fn get_worker_for_fd(fd: u64) -> Option<usize> {
    let global = global_runtime_lock().lock().unwrap();
    global.as_ref().and_then(|rt| rt.fd_worker_map.lock().unwrap().get(&fd).copied())
}

/// Get current worker's completion queue
pub fn get_worker_completions() -> Vec<Completion> {
    WORKER_COMPLETIONS.with(|cell| {
        let mut completions = cell.borrow_mut();
        let result = completions.drain(..).collect();
        result
    })
}

/// Push a completion to the current worker's queue
pub fn push_worker_completion(comp: Completion) {
    WORKER_COMPLETIONS.with(|cell| {
        cell.borrow_mut().push(comp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runtime_init() {
        let rt = AsyncRuntime::new().unwrap();
        // Just test it creates and shuts down cleanly
        drop(rt);
    }
}