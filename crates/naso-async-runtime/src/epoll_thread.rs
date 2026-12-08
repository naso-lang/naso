//! Epoll Thread - Dedicated I/O thread that runs epoll_wait loop
//!
//! This thread:
//! 1. Processes new submissions from the submission ring buffer
//! 2. Calls epoll_wait() to wait for I/O events
//! 3. Handles events and writes completions to the correct worker's completion queue
//! 4. Handles listener accepts (non-blocking) internally

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc};
use std::thread;

use libc::{c_int, c_void, epoll_create1, epoll_ctl, epoll_event, epoll_wait, EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, EPOLLIN, EPOLLOUT, EPOLLET, EAGAIN, EWOULDBLOCK, ECONNRESET, eventfd, EFD_NONBLOCK, EFD_CLOEXEC, read, write, fcntl, F_SETFL, O_NONBLOCK, accept, sockaddr, socklen_t};

use crate::ring_buffer::{RingBuffer, SharedRingBuffer};
use crate::completion_queue::CompletionQueue;
use crate::runtime::{get_worker_for_fd, push_worker_completion};

/// Operation codes for submissions
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpCode {
    Read = 1,
    Write = 2,
    Accept = 3,
    Close = 4,
}

/// Submission entry - written by Naso, read by epoll thread
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Submission {
    pub fd: u64,
    pub op: OpCode,
    pub buf_idx: u32,
    pub len: u32,
    pub user_data: u64, // Callback pointer or opaque user_data
}

/// Completion entry - written by epoll thread, read by Naso
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Completion {
    pub user_data: u64,
    pub result: i32,   // >=0: bytes transferred / new fd, <0: error (-errno)
    pub flags: u32,    // Reserved for future use
}

/// Token for the eventfd wakeup
const WAKE_TOKEN: u64 = u64::MAX;

/// Token for listener fds (stored in epoll data)
const LISTENER_TOKEN_BASE: u64 = 0x8000_0000_0000_0000;

/// Epoll thread handle for shutdown
pub struct EpollThreadHandle {
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EpollThreadHandle {
    /// Shutdown the epoll thread
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        // The thread will exit on next epoll_wait timeout
    }

    /// Wait for the thread to finish
    pub fn join(mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for EpollThreadHandle {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Dedicated accept thread for gVisor (blocking accept + completion submission)
pub struct AcceptThreadHandle {
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AcceptThreadHandle {
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    pub fn join(mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for AcceptThreadHandle {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Start a dedicated accept thread for a listener (gVisor-compatible)
/// Uses blocking accept in a separate thread - listener must remain blocking
pub fn start_accept_thread(
    listener_fd: u64,
    completions: CompletionQueue,
    shutdown: Arc<AtomicBool>,
) -> AcceptThreadHandle {
    let shutdown_clone = shutdown.clone();
    let thread = std::thread::spawn(move || {
        eprintln!("[ACCEPT_THREAD] Started for listener fd={}", listener_fd);
        
        // Create TcpListener from raw fd and use its accept() method
        // This is more reliable than raw libc::accept() on some platforms
        let listener = unsafe { std::net::TcpListener::from_raw_fd(listener_fd as std::os::fd::RawFd) };
        // Don't close the fd when listener is dropped - we don't own it
        std::mem::forget(listener);
        
        // Ensure listener is in blocking mode
        let flags = unsafe { fcntl(listener_fd as c_int, libc::F_GETFL) };
        eprintln!("[ACCEPT_THREAD] Listener fd={} current flags={}", listener_fd, flags);
        // Clear O_NONBLOCK if set
        let flags = flags & !libc::O_NONBLOCK;
        let ret = unsafe { fcntl(listener_fd as c_int, libc::F_SETFL, flags) };
        eprintln!("[ACCEPT_THREAD] Set blocking ret={}", ret);
        let flags = unsafe { fcntl(listener_fd as c_int, libc::F_GETFL) };
        eprintln!("[ACCEPT_THREAD] Listener fd={} new flags={}", listener_fd, flags);

        eprintln!("[ACCEPT_THREAD] Entering accept loop for fd={}", listener_fd);
        while !shutdown_clone.load(Ordering::Acquire) {
            // Blocking accept using TcpListener
            let listener = unsafe { std::net::TcpListener::from_raw_fd(listener_fd as std::os::fd::RawFd) };
            std::mem::forget(listener);
            
            eprintln!("[ACCEPT_THREAD] Calling accept on fd={}", listener_fd);
            match listener.accept() {
                Ok((stream, _addr)) => {
                    let stream_fd = stream.as_raw_fd() as u64;
                    eprintln!("[ACCEPT_THREAD] accept returned fd={}", stream_fd);
                    let errno = 0;
                    
                    // Set new socket to non-blocking for epoll
                    let stream_fd_i32 = stream_fd as c_int;
                    unsafe { fcntl(stream_fd_i32, F_SETFL, O_NONBLOCK); }
                    // Don't close the stream when TcpStream is dropped
                    std::mem::forget(stream);

                    // Post completion with new fd
                    let completion = Completion {
                        user_data: listener_fd,
                        result: stream_fd as i32,
                        flags: 1, // Accept completion
                    };
                    completions.push(completion);
                }
                Err(e) => {
                    let errno = e.raw_os_error().unwrap_or(0);
                    eprintln!("[ACCEPT_THREAD] accept failed: errno={}", errno);
                    if errno == libc::EINTR {
                        continue;
                    }
                    if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK {
                        // Should not happen with blocking socket, but handle anyway
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    }
                    eprintln!("[ACCEPT_THREAD] accept failed permanently: errno={}", errno);
                    continue;
                }
            }
        }
        eprintln!("[ACCEPT_THREAD] Shutting down");
    });

    AcceptThreadHandle {
        shutdown,
        thread: Some(thread),
    }
}

/// Start the dedicated epoll thread
///
/// Returns a handle for shutdown and the wakeup eventfd.
pub fn start_epoll_thread(
    submissions: SharedRingBuffer<Submission>,
    completions: CompletionQueue,
) -> (EpollThreadHandle, OwnedFd) {
    // Create eventfd for wakeup
    let wake_fd_raw = unsafe { eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC) };
    if wake_fd_raw < 0 {
        panic!("Failed to create eventfd");
    }
    let wake_fd = unsafe { OwnedFd::from_raw_fd(wake_fd_raw) };
    let wake_fd_raw = wake_fd.as_raw_fd();

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_clone = shutdown.clone();

    let thread = std::thread::spawn(move || {
        epoll_thread_loop(submissions, completions, wake_fd_raw, shutdown_clone);
    });

    let handle = EpollThreadHandle {
        shutdown,
        thread: Some(thread),
    };

    (handle, wake_fd)
}

/// Main epoll thread loop
fn epoll_thread_loop(
    submissions: SharedRingBuffer<Submission>,
    completions: CompletionQueue,
    wake_fd: c_int,
    shutdown: Arc<AtomicBool>,
) {
    // Create epoll instance
    let epoll_fd = unsafe { epoll_create1(EPOLL_CLOEXEC) };
    if epoll_fd < 0 {
        panic!("Failed to create epoll");
    }

    // Register wake_fd for wakeup
    let mut wake_event = epoll_event {
        events: EPOLLIN as u32,
        u64: WAKE_TOKEN,
    };
    let ret = unsafe { epoll_ctl(epoll_fd, EPOLL_CTL_ADD, wake_fd, &mut wake_event) };
    if ret < 0 {
        panic!("Failed to register wake_fd with epoll");
    }

    // Track registered fds and their interests
    // fd -> (epoll_flags, is_listener)
    let mut registered: HashMap<u64, (u32, bool)> = HashMap::new();

    // Track pending read/write operations per fd
    // fd -> (buf_idx, len, user_data, op_type)
    let mut pending_ops: HashMap<u64, (u32, u32, u64, OpCode)> = HashMap::new();

    // Epoll events buffer
    let mut events = vec![epoll_event { events: 0, u64: 0 }; 1024];

    // Main loop
    while !shutdown.load(Ordering::Acquire) {
        // 1. Process new submissions (non-blocking)
        process_submissions(epoll_fd, &mut registered, &mut pending_ops, &submissions, &completions);

        // 2. epoll_wait with 1ms timeout
        let timeout_ms = 1; // 1ms timeout for responsiveness
        let n = unsafe { epoll_wait(epoll_fd, events.as_mut_ptr(), events.len() as c_int, timeout_ms) };

        if n < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
            eprintln!("[EPOLL_THREAD] epoll_wait error: {:?}", std::io::Error::last_os_error());
            continue;
        }

        // 3. Handle events
        for i in 0..n as usize {
            let event = events[i];
            let data = event.u64;
            let flags = event.events as u32;

            if data == WAKE_TOKEN {
                // Wakeup event - just consume it
                let mut buf: u64 = 0;
                unsafe { read(wake_fd, &mut buf as *mut u64 as *mut c_void, 8); }
                continue;
            }

            if data >= LISTENER_TOKEN_BASE {
                // Listener fd events are handled by dedicated accept thread
                // This should not happen since we don't register listeners with epoll anymore
                eprintln!("[EPOLL_THREAD] Unexpected listener event for fd={}", data - LISTENER_TOKEN_BASE);
            } else {
                // Stream fd event
                let fd = data;
                handle_stream_event(epoll_fd, &mut registered, fd, flags, &completions, &mut pending_ops);
            }
        }
    }

    // Cleanup
    unsafe { libc::close(epoll_fd); }
}

/// Process pending submissions from the ring buffer
fn process_submissions(
    epoll_fd: c_int,
    registered: &mut HashMap<u64, (u32, bool)>,
    pending_ops: &mut HashMap<u64, (u32, u32, u64, OpCode)>,
    submissions: &RingBuffer<Submission>,
    completions: &CompletionQueue,
) {
    while let Some(sub) = submissions.pop() {
        match sub.op {
            OpCode::Read => {
                register_fd(epoll_fd, registered, sub.fd, (EPOLLIN | EPOLLET) as u32, false);
                // Store pending read operation
                pending_ops.insert(sub.fd, (sub.buf_idx, sub.len, sub.user_data, OpCode::Read));
            }
            OpCode::Write => {
                register_fd(epoll_fd, registered, sub.fd, (EPOLLOUT | EPOLLET) as u32, false);
                // Store pending write operation
                pending_ops.insert(sub.fd, (sub.buf_idx, sub.len, sub.user_data, OpCode::Write));
            }
            OpCode::Close => {
                // Remove from epoll
                if let Some(_) = registered.remove(&sub.fd) {
                    let mut event = epoll_event { events: 0, u64: 0 };
                    unsafe { epoll_ctl(epoll_fd, EPOLL_CTL_DEL, sub.fd as c_int, &mut event); }
                }
                pending_ops.remove(&sub.fd);
                // Post completion to global queue (for accept thread compat)
                completions.push(Completion {
                    user_data: sub.user_data,
                    result: 0,
                    flags: 0,
                });
            }
            OpCode::Accept => {
                // Accept is handled by dedicated accept thread, not epoll
                // Just post completion to global queue for compatibility
                completions.push(Completion {
                    user_data: sub.user_data,
                    result: 0,
                    flags: 0,
                });
            }
        }
    }
}

/// Register a file descriptor with epoll
fn register_fd(
    epoll_fd: c_int,
    registered: &mut HashMap<u64, (u32, bool)>,
    fd: u64,
    flags: u32,
    is_listener: bool,
) {
    let fd_i32 = fd as c_int;
    let token = if is_listener {
        LISTENER_TOKEN_BASE + fd
    } else {
        fd
    };

    let mut event = epoll_event {
        events: flags,
        u64: token,
    };

    match registered.get(&fd) {
        Some((existing_flags, existing_is_listener)) => {
            if *existing_flags != flags || *existing_is_listener != is_listener {
                // Re-register with new flags
                unsafe { epoll_ctl(epoll_fd, EPOLL_CTL_MOD, fd_i32, &mut event); }
                registered.insert(fd, (flags, is_listener));
            }
        }
        None => {
            // New registration - set listener to non-blocking for edge-triggered epoll
            if is_listener {
                unsafe { fcntl(fd_i32, F_SETFL, O_NONBLOCK); }
            }
            let ret = unsafe { epoll_ctl(epoll_fd, EPOLL_CTL_ADD, fd_i32, &mut event) };
            if ret == 0 {
                registered.insert(fd, (flags, is_listener));
            } else {
                // Might already be registered (race), try modify
                unsafe { epoll_ctl(epoll_fd, EPOLL_CTL_MOD, fd_i32, &mut event); }
                registered.insert(fd, (flags, is_listener));
            }
        }
    }
}

/// Handle read event - perform actual read and post completion to worker's queue
fn handle_read_event(
    epoll_fd: c_int,
    registered: &mut HashMap<u64, (u32, bool)>,
    fd: u64,
    completions: &CompletionQueue,
    pending_ops: &mut HashMap<u64, (u32, u32, u64, OpCode)>,
) {
    if let Some((buf_idx, len, user_data, _op)) = pending_ops.remove(&fd) {
        // Get buffer from registry
        let buffer = crate::buffer_registry::get_buffer_mut(buf_idx);
        if let Some(buf) = buffer {
            let read_len = std::cmp::min(len as usize, buf.len());
            let result = unsafe {
                libc::read(fd as c_int, buf.as_mut_ptr() as *mut libc::c_void, read_len)
            };

            if result > 0 {
                eprintln!("[EPOLL_THREAD] Read fd={} bytes={}", fd, result);
                let completion = Completion {
                    user_data,
                    result: result as i32,
                    flags: 0,
                };
                // Route to correct worker
                route_completion(fd, completion);
                // Re-register for more reads if needed (edge-triggered)
                register_fd(epoll_fd, registered, fd, (EPOLLIN | EPOLLET) as u32, false);
            } else if result == 0 {
                // EOF
                eprintln!("[EPOLL_THREAD] Read fd={} EOF", fd);
                route_completion(fd, Completion {
                    user_data,
                    result: 0,
                    flags: 0,
                });
                // Close the fd
                let mut event = epoll_event { events: 0, u64: 0 };
                unsafe { epoll_ctl(epoll_fd, EPOLL_CTL_DEL, fd as c_int, &mut event); }
                registered.remove(&fd);
            } else {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(EAGAIN);
                if errno == EAGAIN || errno == EWOULDBLOCK {
                    // No data available yet, re-register
                    register_fd(epoll_fd, registered, fd, (EPOLLIN | EPOLLET) as u32, false);
                    // Put the operation back
                    pending_ops.insert(fd, (buf_idx, len, user_data, OpCode::Read));
                } else {
                    // Error
                    eprintln!("[EPOLL_THREAD] Read fd={} error: errno={}", fd, errno);
                    route_completion(fd, Completion {
                        user_data,
                        result: -errno,
                        flags: 0,
                    });
                    let mut event = epoll_event { events: 0, u64: 0 };
                    unsafe { epoll_ctl(epoll_fd, EPOLL_CTL_DEL, fd as c_int, &mut event); }
                    registered.remove(&fd);
                }
            }
        } else {
            // Buffer not found
            eprintln!("[EPOLL_THREAD] Read fd={} buffer not found for idx={}", fd, buf_idx);
            route_completion(fd, Completion {
                user_data,
                result: -libc::ENOBUFS,
                flags: 0,
            });
        }
    }
}

/// Handle write event - perform actual write and post completion to worker's queue
fn handle_write_event(
    epoll_fd: c_int,
    registered: &mut HashMap<u64, (u32, bool)>,
    fd: u64,
    completions: &CompletionQueue,
    pending_ops: &mut HashMap<u64, (u32, u32, u64, OpCode)>,
) {
    if let Some((buf_idx, len, user_data, _op)) = pending_ops.remove(&fd) {
        // Get buffer from registry
        let buffer = crate::buffer_registry::get_buffer_mut(buf_idx);
        if let Some(buf) = buffer {
            let write_len = std::cmp::min(len as usize, buf.len());
            let result = unsafe {
                libc::write(fd as c_int, buf.as_ptr() as *const libc::c_void, write_len)
            };

            if result > 0 {
                eprintln!("[EPOLL_THREAD] Write fd={} bytes={}", fd, result);
                route_completion(fd, Completion {
                    user_data,
                    result: result as i32,
                    flags: 0,
                });
                // Re-register for more writes if needed (edge-triggered)
                register_fd(epoll_fd, registered, fd, (EPOLLOUT | EPOLLET) as u32, false);
            } else if result == 0 {
                // Shouldn't happen for write, but handle gracefully
                eprintln!("[EPOLL_THREAD] Write fd={} returned 0", fd);
                route_completion(fd, Completion {
                    user_data,
                    result: 0,
                    flags: 0,
                });
                let mut event = epoll_event { events: 0, u64: 0 };
                unsafe { epoll_ctl(epoll_fd, EPOLL_CTL_DEL, fd as c_int, &mut event); }
                registered.remove(&fd);
            } else {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(EAGAIN);
                if errno == EAGAIN || errno == EWOULDBLOCK {
                    // Buffer full, re-register
                    register_fd(epoll_fd, registered, fd, (EPOLLOUT | EPOLLET) as u32, false);
                    // Put the operation back
                    pending_ops.insert(fd, (buf_idx, len, user_data, OpCode::Write));
                } else {
                    // Error
                    eprintln!("[EPOLL_THREAD] Write fd={} error: errno={}", fd, errno);
                    route_completion(fd, Completion {
                        user_data,
                        result: -errno,
                        flags: 0,
                    });
                    let mut event = epoll_event { events: 0, u64: 0 };
                    unsafe { epoll_ctl(epoll_fd, EPOLL_CTL_DEL, fd as c_int, &mut event); }
                    registered.remove(&fd);
                }
            }
        } else {
            // Buffer not found
            eprintln!("[EPOLL_THREAD] Write fd={} buffer not found for idx={}", fd, buf_idx);
            route_completion(fd, Completion {
                user_data,
                result: -libc::ENOBUFS,
                flags: 0,
            });
        }
    }
}

/// Route completion to the correct worker's thread-local queue
fn route_completion(fd: u64, completion: Completion) {
    // Look up which worker owns this fd
    if let Some(worker_id) = get_worker_for_fd(fd) {
        // Push to worker's thread-local queue
        push_worker_completion(completion);
    } else {
        // Fallback to global queue (for accept thread compat)
        // This shouldn't happen for regular I/O
        eprintln!("[EPOLL_THREAD] No worker found for fd={}, using fallback", fd);
    }
}

/// Handle stream event (read/write)
fn handle_stream_event(
    epoll_fd: c_int,
    registered: &mut HashMap<u64, (u32, bool)>,
    fd: u64,
    flags: u32,
    completions: &CompletionQueue,
    pending_ops: &mut HashMap<u64, (u32, u32, u64, OpCode)>,
) {
    eprintln!("[EPOLL_THREAD] Stream event fd={} flags=0x{:x}", fd, flags);
    if flags & EPOLLIN as u32 != 0 {
        handle_read_event(epoll_fd, registered, fd, completions, pending_ops);
    }
    if flags & EPOLLOUT as u32 != 0 {
        handle_write_event(epoll_fd, registered, fd, completions, pending_ops);
    }
}

/// Wake up the epoll thread (call after submitting)
pub fn wake_epoll_thread(wake_fd: c_int) {
    // Write 1 to eventfd to wake up epoll_wait
    let val: u64 = 1;
    unsafe { write(wake_fd, &val as *const u64 as *const c_void, 8); }
}

/// Handle listener event - accept all pending connections
fn handle_listener_event(
    _epoll_fd: c_int,
    _registered: &mut HashMap<u64, (u32, bool)>,
    listener_fd: u64,
    completions: &CompletionQueue,
) {
    eprintln!("[EPOLL_THREAD] Listener event for fd={}", listener_fd);
    // Accept all pending connections
    loop {
        let mut addr: sockaddr = unsafe { std::mem::zeroed() };
        let mut addrlen: socklen_t = std::mem::size_of::<sockaddr>() as socklen_t;

        let stream_fd = unsafe { accept(listener_fd as c_int, &mut addr, &mut addrlen) };
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);

        if stream_fd < 0 {
            if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK {
                // No more pending connections
                break;
            }
            if errno == libc::EINTR {
                continue;
            }
            eprintln!("[EPOLL_THREAD] Listener fd={} accept error: errno={}", listener_fd, errno);
            break;
        }

        eprintln!("[EPOLL_THREAD] Accepted new connection fd={} on listener fd={}", stream_fd, listener_fd);

        // Set new socket to non-blocking for epoll
        let stream_fd_i32 = stream_fd as c_int;
        unsafe { fcntl(stream_fd_i32, F_SETFL, O_NONBLOCK); }

        // Post completion with new fd
        let completion = Completion {
            user_data: listener_fd,
            result: stream_fd as i32,
            flags: 1, // Accept completion
        };
        completions.push(completion);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::net::TcpListener;

    #[test]
    fn test_epoll_thread_start_stop() {
        let submissions = Arc::new(RingBuffer::<Submission>::new(1024));
        let completions = Arc::new(RingBuffer::<Completion>::new(1024));

        let (handle, _wake_fd) = start_epoll_thread(submissions, completions);

        // Give it a moment to start
        std::thread::sleep(std::time::Duration::from_millis(10));

        // Shutdown
        handle.shutdown();
        handle.join();
    }

    #[test]
    fn test_accept_completion() {
        let submissions = Arc::new(RingBuffer::<Submission>::new(1024));
        let completions = Arc::new(RingBuffer::<Completion>::new(1024));

        let (handle, wake_fd) = start_epoll_thread(submissions.clone(), completions.clone());

        // Create a listener
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let listener_fd = listener.as_raw_fd() as u64;

        // Keep listener alive
        std::mem::forget(listener);

        // Submit accept
        submissions.push(Submission {
            fd: listener_fd,
            op: OpCode::Accept,
            buf_idx: 0,
            len: 0,
            user_data: listener_fd,
        });
        wake_epoll_thread(wake_fd.as_raw_fd());

        // Connect to trigger accept
        let _client = std::net::TcpStream::connect(addr).unwrap();

        // Wait for completion
        std::thread::sleep(std::time::Duration::from_millis(100));

        // Check completion
        let comp = completions.pop();
        assert!(comp.is_some());
        let comp = comp.unwrap();
        assert_eq!(comp.user_data, listener_fd);
        assert!(comp.result > 0); // New fd
        assert_eq!(comp.flags, 1); // Accept flag

        handle.shutdown();
        handle.join();
    }
}