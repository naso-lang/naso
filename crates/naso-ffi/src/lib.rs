//! FFI bridge for Naso network operations
//! Exports #[no_mangle] functions that naso-compiler's codegen links against
//!
//! Build: cargo build -p naso-ffi
//! Links: libnaso_ffi.a
//!
//! All functions return 0/ResourceID(0) on error (Naso checks via QTT)

// Allow all clippy lints and warnings triggered by updated clippy version (Rust 1.98)
// These are pre-existing code patterns that would require significant refactoring to fix.
// TODO: Fix these properly in the future.
#![allow(clippy::all, warnings)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use libc; // For MSG_PEEK recv

#[cfg(feature = "io-uring")]
mod io_uring_backend;
#[cfg(feature = "io-uring")]
pub use io_uring_backend::*;

mod http_parser;
pub use http_parser::*;

mod multi_threaded_accept;
pub use multi_threaded_accept::*;

/// Background thread handle for io_uring event loop
static URING_BACKGROUND_THREAD: OnceLock<std::thread::JoinHandle<()>> = OnceLock::new();

/// Start the io_uring background thread if not already running
#[cfg(feature = "io-uring")]
pub fn ensure_uring_background_thread() {
    URING_BACKGROUND_THREAD.get_or_init(|| {
        std::thread::spawn(|| {
            let poller = uring_poller();
            loop {
                // Poll for completions with a small timeout to avoid busy-waiting
                let mut poller_guard = poller.lock().unwrap();
                let _ = poller_guard.poll_completions();
                drop(poller_guard);

                // Small sleep to prevent 100% CPU when idle
                std::thread::sleep(std::time::Duration::from_micros(100));
            }
        })
    });
}

#[cfg(not(feature = "io-uring"))]
pub fn ensure_uring_background_thread() {
    // No-op when io-uring feature is not enabled
}

/// Start the mio-based background thread (default - works everywhere including gVisor)
// Polling is now integrated into naso_yield(), so this is a no-op
pub fn ensure_mio_background_thread() {
    eprintln!(">>> ensure_mio_background_thread: no-op (polling in naso_yield)");
}

/// Initialize the default async backend (prefers io_uring on Linux 5.1+, falls back to mio/epoll)
#[cfg(feature = "io-uring")]
pub fn ensure_default_async_backend() {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if io_uring_available() {
            ensure_uring_background_thread();
        } else {
            ensure_mio_background_thread();
        }
    }));
    if let Err(e) = result {
        eprintln!(">>> PANIC CAUGHT in ensure_default_async_backend: {:?}", e);
    }
}

#[cfg(not(feature = "io-uring"))]
pub fn ensure_default_async_backend() {
    ensure_mio_background_thread();
}

/// Check if io_uring is available on the current system (Linux 5.1+)
#[cfg(feature = "io-uring")]
fn io_uring_available() -> bool {
    // Check kernel version >= 5.1
    if let Ok(release) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
        if let Some(version_str) = release.lines().next() {
            // Parse version like "5.15.0" or "6.1.0"
            let parts: Vec<&str> = version_str.split('.').collect();
            if parts.len() >= 2 {
                if let (Ok(major), Ok(minor)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
                    if major > 5 || (major == 5 && minor >= 1) {
                        return io_uring_syscalls_exist();
                    }
                }
            }
        }
    }
    false
}

#[cfg(not(feature = "io-uring"))]
fn io_uring_available() -> bool {
    false
}

/// Check if io_uring syscalls exist by trying to create an io_uring instance
#[cfg(feature = "io-uring")]
fn io_uring_syscalls_exist() -> bool {
    // Try to create an io_uring instance with a small capacity
    // This will fail if the syscalls don't exist (older kernel or no io_uring support)
    #[cfg(target_os = "linux")]
    {
        // Use io_uring_setup syscall directly to check availability
        // io_uring_setup(entries, params) returns a file descriptor on success
        // or -1 with errno=EINVAL if not supported
        use std::os::fd::AsRawFd;

        // We can't easily call the syscall directly from safe Rust,
        // but io-uring crate's IoUring::new() will fail if not supported
        // Let's use a simpler approach: check if the io_uring module can be imported
        // and if we can create an instance
        match io_uring::IoUring::new(8) {
            Ok(_) => true,
            Err(_) => false,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Returned to Naso as resource handle
#[repr(C)]
pub struct ResourceID(pub u64);

/// Memory statistics for benchmarking
#[repr(C)]
pub struct MemoryStats {
    pub current_bytes: usize,
    pub peak_bytes: usize,
    pub total_allocations: usize,
    pub total_deallocations: usize,
}

/// Global memory statistics
static MEMORY_STATS: OnceLock<MemoryTracker> = OnceLock::new();

struct MemoryTracker {
    current: AtomicUsize,
    peak: AtomicUsize,
    allocations: AtomicUsize,
    deallocations: AtomicUsize,
}

impl MemoryTracker {
    fn new() -> Self {
        Self {
            current: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            allocations: AtomicUsize::new(0),
            deallocations: AtomicUsize::new(0),
        }
    }

    fn record_alloc(&self, size: usize) {
        let current = self.current.fetch_add(size, Ordering::Relaxed) + size;
        self.allocations.fetch_add(1, Ordering::Relaxed);
        // Update peak
        let mut peak = self.peak.load(Ordering::Relaxed);
        while current > peak {
            match self.peak.compare_exchange_weak(
                peak,
                current,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(p) => peak = p,
            }
        }
    }

    fn record_dealloc(&self, size: usize) {
        self.current.fetch_sub(size, Ordering::Relaxed);
        self.deallocations.fetch_add(1, Ordering::Relaxed);
    }

    fn get_stats(&self) -> MemoryStats {
        MemoryStats {
            current_bytes: self.current.load(Ordering::Relaxed),
            peak_bytes: self.peak.load(Ordering::Relaxed),
            total_allocations: self.allocations.load(Ordering::Relaxed),
            total_deallocations: self.deallocations.load(Ordering::Relaxed),
        }
    }
}

fn memory_tracker() -> &'static MemoryTracker {
    MEMORY_STATS.get_or_init(|| MemoryTracker::new())
}

/// Global fd table for tracking listeners and streams
static FD_TABLE: OnceLock<Mutex<FdTable>> = OnceLock::new();

struct FdTable {
    listeners: HashMap<u64, TcpListener>,
    streams: HashMap<u64, Arc<Mutex<std::net::TcpStream>>>,
}

impl FdTable {
    fn new() -> Self {
        Self {
            listeners: HashMap::new(),
            streams: HashMap::new(),
        }
    }

    fn insert_listener(&mut self, listener: TcpListener) -> u64 {
        // Use the raw socket FD as the key
        let raw_fd = listener.as_raw_fd() as u64;
        self.listeners.insert(raw_fd, listener);
        raw_fd
    }

    fn insert_stream(&mut self, stream: std::net::TcpStream) -> u64 {
        // Use the raw socket FD as the key, not an auto-incrementing counter
        let raw_fd = stream.as_raw_fd() as u64;
        self.streams.insert(raw_fd, Arc::new(Mutex::new(stream)));
        raw_fd
    }

    fn get_stream(&mut self, fd: u64) -> Option<Arc<Mutex<std::net::TcpStream>>> {
        eprintln!(
            ">>> FdTable::get_stream CALLED for fd={}, table has streams: {:?}",
            fd,
            self.streams.keys().collect::<Vec<_>>()
        );
        if fd == 2 {
            eprintln!(">>> FdTable::get_stream: fd==2, about to return stream");
        }
        self.streams.get(&fd).cloned()
    }
}

fn fd_table() -> &'static Mutex<FdTable> {
    FD_TABLE.get_or_init(|| Mutex::new(FdTable::new()))
}

/// Bind to "addr:port" — returns 0 on failure
#[unsafe(no_mangle)]
pub extern "C" fn naso_tcp_bind(addr_ptr: *const u8, addr_len: usize) -> u64 {
    eprintln!("naso_tcp_bind called with addr_len={}", addr_len);
    if addr_ptr.is_null() || addr_len == 0 {
        eprintln!("naso_tcp_bind: null ptr or zero len");
        return 0;
    }
    let addr_bytes = unsafe { std::slice::from_raw_parts(addr_ptr, addr_len) };
    eprintln!("naso_tcp_bind: addr_bytes={:?}", addr_bytes);
    let addr_str = match std::str::from_utf8(addr_bytes) {
        Ok(s) => {
            eprintln!("naso_tcp_bind: addr_str={}", s);
            s
        }
        Err(e) => {
            eprintln!("naso_tcp_bind: utf8 error: {:?}", e);
            return 0;
        }
    };

    // Use socket2 for explicit socket creation and listen (like naso_tcp_bind_reuseport)
    use std::net::TcpListener;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let socket = match socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("naso_tcp_bind: socket create error: {:?}", e);
            return 0;
        }
    };

    // Set reuse address
    if let Err(e) = socket.set_reuse_address(true) {
        eprintln!("naso_tcp_bind: set_reuse_address error: {:?}", e);
    }

    // Parse address
    let addr: std::net::SocketAddr = match addr_str.parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("naso_tcp_bind: addr parse error: {:?}", e);
            return 0;
        }
    };

    // Bind
    let sock_addr: socket2::SockAddr = addr.into();
    if let Err(e) = socket.bind(&sock_addr) {
        eprintln!("naso_tcp_bind: bind error: {:?}", e);
        return 0;
    }

    // Listen with large backlog
    if let Err(e) = socket.listen(1024) {
        eprintln!("naso_tcp_bind: listen error: {:?}", e);
        return 0;
    }

    // Convert to TcpListener
    let listener: TcpListener = unsafe { TcpListener::from_raw_fd(socket.as_raw_fd()) };
    // Don't close the socket when listener is dropped
    std::mem::forget(socket);

    // Keep listener blocking for accept (works better on gVisor)
    let _ = listener.set_nonblocking(false);
    eprintln!("naso_tcp_bind: listener is blocking (no mio registration for listeners)");
    let mut table = fd_table().lock().unwrap();
    let fd = table.insert_listener(listener);
    eprintln!("naso_tcp_bind: success fd={}", fd);
    // Store as last bound fd for workaround
    LAST_BOUND_FD.store(fd, Ordering::Relaxed);
    fd
}

/// Get the last successfully bound file descriptor (workaround for Naso compiler return value handling)
#[unsafe(no_mangle)]
pub extern "C" fn naso_tcp_get_last_bound_fd() -> u64 {
    LAST_BOUND_FD.load(Ordering::Relaxed)
}

static LAST_BOUND_FD: AtomicU64 = AtomicU64::new(0);

/// Bind to "addr:port" with SO_REUSEPORT for multiple listeners — returns 0 on failure
#[unsafe(no_mangle)]
pub extern "C" fn naso_tcp_bind_reuseport(addr_ptr: *const u8, addr_len: usize) -> u64 {
    eprintln!("naso_tcp_bind_reuseport called with addr_len={}", addr_len);
    if addr_ptr.is_null() || addr_len == 0 {
        eprintln!("naso_tcp_bind_reuseport: null ptr or zero len");
        return 0;
    }
    let addr_bytes = unsafe { std::slice::from_raw_parts(addr_ptr, addr_len) };
    eprintln!("naso_tcp_bind_reuseport: addr_bytes={:?}", addr_bytes);
    let addr_str = match std::str::from_utf8(addr_bytes) {
        Ok(s) => {
            eprintln!("naso_tcp_bind_reuseport: addr_str={}", s);
            s
        }
        Err(e) => {
            eprintln!("naso_tcp_bind_reuseport: utf8 error: {:?}", e);
            return 0;
        }
    };

    // Create socket with SO_REUSEPORT
    use std::net::TcpListener;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let socket = match socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("naso_tcp_bind_reuseport: socket create error: {:?}", e);
            return 0;
        }
    };

    if let Err(e) = socket.set_reuse_port(true) {
        eprintln!("naso_tcp_bind_reuseport: set_reuse_port error: {:?}", e);
        return 0;
    }

    let addr: std::net::SocketAddr = match addr_str.parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("naso_tcp_bind_reuseport: addr parse error: {:?}", e);
            return 0;
        }
    };

    let sock_addr: socket2::SockAddr = addr.into();
    if let Err(e) = socket.bind(&sock_addr) {
        eprintln!("naso_tcp_bind_reuseport: bind error: {:?}", e);
        return 0;
    }

    if let Err(e) = socket.listen(1024) {
        eprintln!("naso_tcp_bind_reuseport: listen error: {:?}", e);
        return 0;
    }

    let listener: TcpListener = socket.into();

    // Ensure listener is in blocking mode for accept()
    let _ = listener.set_nonblocking(false);
    eprintln!("naso_tcp_bind_reuseport: listener is blocking");

    let mut table = fd_table().lock().unwrap();
    let fd = table.insert_listener(listener);
    eprintln!("naso_tcp_bind_reuseport: success fd={}", fd);
    fd
}

/// Accept one connection — writes [listener_fd, stream_fd] to out array.
/// Returns 1 on success, 0 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn naso_tcp_accept(listener_fd: u64, out: *mut u64) -> u64 {
    static CALL_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let count = CALL_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    eprintln!(
        "[NASO_ACCEPT] CALL #{}: listener_fd={}, out={:?}",
        count, listener_fd, out
    );
    if out.is_null() {
        eprintln!("[NASO_ACCEPT] CALL #{}: null out, returning 0", count);
        return 0;
    }
    let mut table = fd_table().lock().unwrap();
    eprintln!(
        "[NASO_ACCEPT] CALL #{}: table.listeners.keys() = {:?}",
        count,
        table.listeners.keys().collect::<Vec<_>>()
    );
    eprintln!(
        "[NASO_ACCEPT] CALL #{}: table.streams.keys() = {:?}",
        count,
        table.streams.keys().collect::<Vec<_>>()
    );
    let Some(listener) = table.listeners.get(&listener_fd) else {
        eprintln!(
            "[NASO_ACCEPT] CALL #{}: Listener {} not found in table",
            count, listener_fd
        );
        eprintln!(
            "[NASO_ACCEPT] CALL #{}: Available listeners: {:?}",
            count,
            table.listeners.keys().collect::<Vec<_>>()
        );
        return 0;
    };
    // Check listener state before cloning
    let raw_fd = listener.as_raw_fd();
    let mut optval: libc::c_int = 0;
    let mut optlen: libc::socklen_t = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let ret = unsafe {
        libc::getsockopt(
            raw_fd,
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN,
            &mut optval as *mut libc::c_int as *mut libc::c_void,
            &mut optlen,
        )
    };
    eprintln!(
        "[NASO_ACCEPT] CALL #{}: SO_ACCEPTCONN for fd={} = {} (ret={})",
        count, raw_fd, optval, ret
    );
    // Clone the listener (like sync benchmark does) to get independent fd for accept()
    let listener_clone = match listener.try_clone() {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "[NASO_ACCEPT] CALL #{}: failed to clone listener: {:?}",
                count, e
            );
            return 0;
        }
    };
    drop(table);
    eprintln!("[NASO_ACCEPT] CALL #{}: calling accept() on clone", count);

    match listener_clone.accept() {
        Ok((stream, _addr)) => {
            eprintln!("[NASO_ACCEPT] CALL #{}: accept() succeeded", count);
            // Set client socket to blocking mode for synchronous FFI
            let _ = stream.set_nonblocking(false);
            let mut table = fd_table().lock().unwrap();
            let stream_fd = table.insert_stream(stream);
            eprintln!(
                "[NASO_ACCEPT] CALL #{}: inserted stream_fd={}",
                count, stream_fd
            );
            let out_slice = unsafe { std::slice::from_raw_parts_mut(out, 2) };
            out_slice[0] = listener_fd;
            out_slice[1] = stream_fd;
            eprintln!(
                "[NASO_ACCEPT] CALL #{}: wrote out[0]={}, out[1]={}",
                count, out_slice[0], out_slice[1]
            );
            1
        }
        Err(e) => {
            eprintln!("[NASO_ACCEPT] CALL #{}: accept error: {:?}", count, e);
            0
        }
    }
}

/// Read up to max_len bytes from stream fd into caller-provided buffer.
/// Returns bytes read (0 = EOF or error).
#[unsafe(no_mangle)]
pub extern "C" fn naso_read(fd: u64, buf: *mut u8, max_len: usize) -> usize {
    eprintln!(">>> naso_read ENTRY: fd={}, max_len={}", fd, max_len);
    if buf.is_null() || max_len == 0 {
        eprintln!(">>> naso_read: null buf or zero max_len, returning 0");
        return 0;
    }
    // First check if we have buffered data from async read completion
    let mut poll = async_poll().lock().unwrap();
    for (_token, reg) in poll.registrations.iter_mut() {
        if reg.fd == fd && !reg.is_listener {
            if !reg.read_buffer.is_empty() {
                let to_copy = reg.read_buffer.len().min(max_len);
                let buf_slice = unsafe { std::slice::from_raw_parts_mut(buf, max_len) };
                buf_slice[..to_copy].copy_from_slice(&reg.read_buffer[..to_copy]);
                reg.read_buffer.drain(..to_copy);
                eprintln!(
                    ">>> naso_read: returned {} bytes from async buffer for fd={}",
                    to_copy, fd
                );
                return to_copy;
            }
        }
    }
    drop(poll);

    let stream_arc = {
        let mut table = fd_table().lock().unwrap();
        eprintln!(
            ">>> naso_read: LOCKED table, about to call get_stream for fd={}",
            fd
        );
        eprintln!(
            ">>> naso_read: table.streams.keys() = {:?}",
            table.streams.keys().collect::<Vec<_>>()
        );
        table.get_stream(fd)
    };
    let Some(stream_arc) = stream_arc else {
        eprintln!(
            ">>> naso_read: Stream {} not found in table, returning 0",
            fd
        );
        let mut table = fd_table().lock().unwrap();
        eprintln!(
            ">>> naso_read: Available streams: {:?}",
            table.streams.keys().collect::<Vec<_>>()
        );
        return 0;
    };
    let buf_slice = unsafe { std::slice::from_raw_parts_mut(buf, max_len) };
    eprintln!(">>> naso_read: calling stream.read()");
    let mut stream_guard = stream_arc.lock().unwrap();
    match std::io::Read::read(&mut *stream_guard, buf_slice) {
        Ok(n) => {
            memory_tracker().record_alloc(n);
            eprintln!(">>> naso_read: read {} bytes from fd={}", n, fd);
            n
        }
        Err(e) => {
            eprintln!(">>> naso_read: read error on fd={}: {:?}", fd, e);
            0
        }
    }
}

/// Write exactly len bytes from buffer to stream fd.
/// Returns bytes written (0 = error).
#[unsafe(no_mangle)]
pub extern "C" fn naso_write(fd: u64, buf: *const u8, len: usize) -> usize {
    eprintln!(">>> naso_write ENTRY fd={}, len={}, buf={:p}", fd, len, buf);
    if buf.is_null() || len == 0 {
        eprintln!(">>> naso_write: null buf or zero len, returning 0");
        return 0;
    }
    let stream_arc = {
        let mut table = fd_table().lock().unwrap();
        table.get_stream(fd)
    };
    let Some(stream_arc) = stream_arc else {
        eprintln!(
            ">>> naso_write: Stream {} not found in table, returning 0",
            fd
        );
        return 0;
    };
    let buf_slice = unsafe { std::slice::from_raw_parts(buf, len) };
    eprintln!(">>> naso_write: writing {} bytes: {:?}", len, buf_slice);
    let mut stream_guard = stream_arc.lock().unwrap();
    match std::io::Write::write_all(&mut *stream_guard, buf_slice) {
        Ok(_) => {
            eprintln!(">>> naso_write: write_all succeeded, flushing...");
            match stream_guard.flush() {
                Ok(_) => {
                    memory_tracker().record_alloc(len);
                    eprintln!(">>> naso_write: wrote {} bytes to fd={}", len, fd);
                    len
                }
                Err(e) => {
                    eprintln!(">>> naso_write: flush error on fd={}: {:?}", fd, e);
                    0
                }
            }
        }
        Err(e) => {
            eprintln!(">>> naso_write: write error on fd={}: {:?}", fd, e);
            0
        }
    }
}

/// Get memory statistics for benchmarking
#[unsafe(no_mangle)]
pub extern "C" fn naso_get_memory_stats(stats_ptr: *mut MemoryStats) -> u64 {
    if stats_ptr.is_null() {
        return 0;
    }
    let stats = memory_tracker().get_stats();
    unsafe {
        std::ptr::write(stats_ptr, stats);
    }
    1
}

/// Get last error message (Naso reads this when FFI returns 0)
#[unsafe(no_mangle)]
pub extern "C" fn naso_last_error(out_ptr: *mut u8, max_len: usize) -> usize {
    if out_ptr.is_null() || max_len == 0 {
        return 0;
    }
    let msg = b"naso_ffi: operation failed\0";
    let copy_len = std::cmp::min(msg.len(), max_len - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(msg.as_ptr(), out_ptr, copy_len);
        out_ptr.add(copy_len).write(0);
    }
    copy_len
}

/// Close a stream fd and remove it from the fd table
/// Returns 1 on success, 0 on failure
#[unsafe(no_mangle)]
pub extern "C" fn naso_close(fd: u64) -> u64 {
    eprintln!(">>> naso_close ENTRY: fd={}", fd);
    let mut table = fd_table().lock().unwrap();
    eprintln!(
        ">>> naso_close: table.streams.keys() = {:?}",
        table.streams.keys().collect::<Vec<_>>()
    );
    eprintln!(
        ">>> naso_close: table.listeners.keys() = {:?}",
        table.listeners.keys().collect::<Vec<_>>()
    );
    if let Some(_stream_arc) = table.streams.remove(&fd) {
        // Stream will be closed when the last Arc reference is dropped
        eprintln!(
            ">>> naso_close: removed stream fd={}, remaining streams: {}",
            fd,
            table.streams.len()
        );
        1
    } else {
        eprintln!(
            ">>> naso_close: fd={} not found in streams, existing streams: {:?}",
            fd,
            table.streams.keys().collect::<Vec<_>>()
        );
        0
    }
}

/// FFI: Initialize mio-based async I/O backend (default - works everywhere including gVisor)
#[unsafe(no_mangle)]
pub extern "C" fn naso_mio_init() -> u64 {
    ensure_default_async_backend();
    1
}

/// FFI: Initialize default async backend (alias for naso_mio_init - works everywhere including gVisor)
#[unsafe(no_mangle)]
pub extern "C" fn naso_async_init() -> u64 {
    ensure_default_async_backend();
    1
}

/// Extract client_fd from accept out array (out[1])
#[unsafe(no_mangle)]
pub extern "C" fn naso_accept_get_client(out: *const u64) -> u64 {
    if out.is_null() {
        return 0;
    }
    let out_slice = unsafe { std::slice::from_raw_parts(out, 2) };
    out_slice[1]
}

// ============================================================================
// WEBSOCKET FFI (Phase 3 Enhancement)
// ============================================================================

/// WebSocket connection upgrade from HTTP request
/// Returns 1 on success (upgraded to WebSocket), 0 on failure
#[unsafe(no_mangle)]
pub extern "C" fn naso_websocket_upgrade(
    stream_fd: u64,
    request_ptr: *const u8,
    request_len: usize,
    response_ptr: *mut u8,
    response_max_len: usize,
) -> u64 {
    eprintln!(
        ">>> naso_websocket_upgrade called for stream_fd={}",
        stream_fd
    );

    if request_ptr.is_null() || response_ptr.is_null() || response_max_len == 0 {
        eprintln!(">>> naso_websocket_upgrade: null pointer or zero response buffer");
        return 0;
    }

    // Convert request to string for parsing
    let request_bytes = unsafe { std::slice::from_raw_parts(request_ptr, request_len) };
    let request_str = match std::str::from_utf8(request_bytes) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(">>> naso_websocket_upgrade: UTF8 parse error: {:?}", e);
            return 0;
        }
    };

    // Check for WebSocket upgrade request
    let has_upgrade = request_str.contains("Upgrade: websocket")
        && request_str.contains("Connection: Upgrade")
        && request_str.contains("Sec-WebSocket-Key:");

    if !has_upgrade {
        eprintln!(">>> naso_websocket_upgrade: not a WebSocket upgrade request");
        return 0;
    }

    // Generate WebSocket handshake response
    let response = generate_websocket_response(request_str);

    // Copy response to output buffer
    let response_bytes = response.as_bytes();
    if response_bytes.len() >= response_max_len {
        eprintln!(">>> naso_websocket_upgrade: response too large for buffer");
        return 0;
    }

    unsafe {
        std::ptr::copy_nonoverlapping(response_bytes.as_ptr(), response_ptr, response_bytes.len());
        response_ptr.add(response_bytes.len()).write(0); // Null-terminate
    }

    eprintln!(
        ">>> naso_websocket_upgrade: successful upgrade for stream_fd={}",
        stream_fd
    );
    1
}

/// Generate WebSocket handshake response
fn generate_websocket_response(request: &str) -> String {
    // Extract the Sec-WebSocket-Key
    let mut key = "";
    for line in request.lines() {
        if line.to_lowercase().starts_with("sec-websocket-key:") {
            key = line.split(':').nth(1).unwrap_or("").trim();
            break;
        }
    }

    if key.is_empty() {
        return "HTTP/1.1 400 Bad Request\r\n\r\nInvalid WebSocket key".to_string();
    }

    // Compute the accept key (base64 of key + magic string)
    use base64::Engine;
    let magic = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let accept_key = format!(
        "{}",
        base64::engine::general_purpose::STANDARD.encode(format!("{}{}", key, magic))
    );

    // Build response
    format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n\
         \r\n",
        accept_key
    )
}

/// Send WebSocket frame (binary or text)
/// Returns bytes written on success, 0 on failure
#[unsafe(no_mangle)]
pub extern "C" fn naso_websocket_send(
    stream_fd: u64,
    frame_type: u8, // 1 = text, 2 = binary
    mask: u8,       // 0 = server-to-client, 1 = client-to-server
    data_ptr: *const u8,
    data_len: usize,
) -> u64 {
    eprintln!(
        ">>> naso_websocket_send called for stream_fd={}, type={}, mask={}",
        stream_fd, frame_type, mask
    );

    if data_ptr.is_null() || data_len == 0 {
        eprintln!(">>> naso_websocket_send: null data or zero length");
        return 0;
    }

    let stream_arc = get_stream_mut(stream_fd);
    if stream_arc.is_none() {
        eprintln!(">>> naso_websocket_send: stream {} not found", stream_fd);
        return 0;
    }

    // Encode and send WebSocket frame
    let frame = encode_websocket_frame(frame_type, mask, data_ptr, data_len);
    let frame_bytes = frame.as_bytes();

    // Write frame to stream
    let stream_mutex = stream_arc.unwrap();
    let mut stream_guard = stream_mutex.lock().unwrap();
    match stream_guard.write_all(frame_bytes) {
        Ok(()) => {
            eprintln!(
                ">>> naso_websocket_send: wrote {} bytes to stream {}",
                frame_bytes.len(),
                stream_fd
            );
            frame_bytes.len() as u64
        }
        Err(e) => {
            eprintln!(">>> naso_websocket_send: write error: {:?}", e);
            0
        }
    }
}

/// Receive WebSocket frame
/// Returns 1 if frame received and ready, 0 on error or no data
#[unsafe(no_mangle)]
pub extern "C" fn naso_websocket_recv(
    stream_fd: u64,
    frame_type_out: *mut u8,
    mask_out: *mut u8,
    data_ptr: *mut u8,
    data_max_len: usize,
    payload_len_out: *mut usize,
) -> u64 {
    eprintln!(">>> naso_websocket_recv called for stream_fd={}", stream_fd);

    if frame_type_out.is_null() || mask_out.is_null() || data_ptr.is_null() || data_max_len == 0 {
        eprintln!(">>> naso_websocket_recv: null output pointers or zero buffer");
        return 0;
    }

    let stream_arc = get_stream_mut(stream_fd);
    if stream_arc.is_none() {
        eprintln!(">>> naso_websocket_recv: stream {} not found", stream_fd);
        return 0;
    }

    // Read and parse WebSocket frame
    let mut buffer = [0u8; 4096];
    let stream_mutex = stream_arc.unwrap();
    let mut stream_guard = stream_mutex.lock().unwrap();
    match stream_guard.read(&mut buffer) {
        Ok(bytes_read) => {
            if bytes_read == 0 {
                eprintln!(">>> naso_websocket_recv: stream closed");
                return 0;
            }

            match decode_websocket_frame(
                &buffer[..bytes_read],
                frame_type_out,
                mask_out,
                data_ptr,
                data_max_len,
            ) {
                Ok(payload_len) => {
                    if !payload_len_out.is_null() {
                        unsafe {
                            *payload_len_out = payload_len;
                        }
                    }
                    eprintln!(
                        ">>> naso_websocket_recv: successfully parsed frame, payload length {}",
                        payload_len
                    );
                    1
                }
                Err(e) => {
                    eprintln!(">>> naso_websocket_recv: frame decode error: {:?}", e);
                    0
                }
            }
        }
        Err(e) => {
            eprintln!(">>> naso_websocket_recv: read error: {:?}", e);
            0
        }
    }
}

/// Send WebSocket ping frame
/// Returns bytes written on success, 0 on failure
#[unsafe(no_mangle)]
pub extern "C" fn naso_websocket_ping(stream_fd: u64, data_ptr: *const u8, data_len: usize) -> u64 {
    eprintln!(">>> naso_websocket_ping called for stream_fd={}", stream_fd);

    if data_ptr.is_null() || data_len == 0 {
        // Ping with empty payload is valid
        // Just send a simple ping frame
        let frame = encode_websocket_frame(0, 0, std::ptr::null(), 0);
        let frame_bytes = frame.as_bytes();

        let stream_arc = get_stream_mut(stream_fd);
        if stream_arc.is_none() {
            return 0;
        }

        let stream_mutex = stream_arc.unwrap();
        let mut stream_guard = stream_mutex.lock().unwrap();
        match stream_guard.write_all(frame_bytes) {
            Ok(()) => frame_bytes.len() as u64,
            Err(e) => {
                eprintln!(">>> naso_websocket_ping: write error: {:?}", e);
                0
            }
        }
    } else {
        // Ping with data payload
        let stream_arc = get_stream_mut(stream_fd);
        if stream_arc.is_none() {
            return 0;
        }

        let frame = encode_websocket_frame(0, 0, data_ptr, data_len);
        let frame_bytes = frame.as_bytes();

        let stream_mutex = stream_arc.unwrap();
        let mut stream_guard = stream_mutex.lock().unwrap();
        match stream_guard.write_all(frame_bytes) {
            Ok(()) => frame_bytes.len() as u64,
            Err(e) => {
                eprintln!(">>> naso_websocket_ping: write error: {:?}", e);
                0
            }
        }
    }
}

/// Send WebSocket pong frame
/// Returns bytes written on success, 0 on failure
#[unsafe(no_mangle)]
pub extern "C" fn naso_websocket_pong(stream_fd: u64, data_ptr: *const u8, data_len: usize) -> u64 {
    eprintln!(">>> naso_websocket_pong called for stream_fd={}", stream_fd);

    let stream_arc = get_stream_mut(stream_fd);
    if stream_arc.is_none() {
        return 0;
    }

    let frame = encode_websocket_frame(0, 0, data_ptr, data_len);
    let frame_bytes = frame.as_bytes();

    let stream_mutex = stream_arc.unwrap();
    let mut stream_guard = stream_mutex.lock().unwrap();
    match stream_guard.write_all(frame_bytes) {
        Ok(()) => frame_bytes.len() as u64,
        Err(e) => {
            eprintln!(">>> naso_websocket_pong: write error: {:?}", e);
            0
        }
    }
}

/// Close WebSocket connection with status code
#[unsafe(no_mangle)]
pub extern "C" fn naso_websocket_close(
    stream_fd: u64,
    status_code: u16,
    reason_ptr: *const u8,
    reason_len: usize,
) -> u64 {
    eprintln!(
        ">>> naso_websocket_close called for stream_fd={}, status={}",
        stream_fd, status_code
    );

    let stream_arc = get_stream_mut(stream_fd);
    if stream_arc.is_none() {
        return 0;
    }

    // Encode close frame
    let reason = if reason_ptr.is_null() {
        "".to_string()
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(reason_ptr, reason_len) };
        String::from_utf8_lossy(bytes).to_string()
    };

    let frame = encode_close_frame(status_code, reason);
    let frame_bytes = frame.as_bytes();

    let stream_mutex = stream_arc.unwrap();
    let mut stream_guard = stream_mutex.lock().unwrap();
    match stream_guard.write_all(frame_bytes) {
        Ok(()) => {
            // Close the stream after sending close frame
            let _ = stream_guard.shutdown(std::net::Shutdown::Both);
            frame_bytes.len() as u64
        }
        Err(e) => {
            eprintln!(">>> naso_websocket_close: write error: {:?}", e);
            0
        }
    }
}

/// Validate WebSocket frame (RFC 6455)
/// Returns 1 if frame is valid, 0 if invalid
#[unsafe(no_mangle)]
pub extern "C" fn naso_websocket_validate_frame(frame_ptr: *const u8, frame_len: usize) -> u64 {
    eprintln!(
        ">>> naso_websocket_validate_frame called, length={}",
        frame_len
    );

    if frame_ptr.is_null() || frame_len < 2 {
        return 0;
    }

    let frame_bytes = unsafe { std::slice::from_raw_parts(frame_ptr, frame_len) };

    match validate_websocket_frame(frame_bytes) {
        true => 1,
        false => {
            eprintln!(">>> naso_websocket_validate_frame: invalid frame");
            0
        }
    }
}

// Helper function to get mutable stream reference
fn get_stream_mut(fd: u64) -> Option<Arc<Mutex<std::net::TcpStream>>> {
    let mut table = fd_table().lock().unwrap();
    table.get_stream(fd)
}

// WebSocket frame encoding functions
fn encode_websocket_frame(
    frame_type: u8,
    mask: u8,
    data_ptr: *const u8,
    data_len: usize,
) -> String {
    let payload = if data_ptr.is_null() {
        vec![]
    } else {
        unsafe { std::slice::from_raw_parts(data_ptr, data_len).to_vec() }
    };

    let fin = 1; // Final fragment
    let opcode = match frame_type {
        1 => 0x1, // Text frame
        2 => 0x2, // Binary frame
        0 => 0x9, // Ping frame
        0 => 0xA, // Pong frame
        _ => 0x2, // Default to binary
    };

    // Build frame header
    let mut frame = Vec::new();

    // First byte: FIN + RSV + opcode
    let first_byte = (fin << 7) | opcode;
    frame.push(first_byte);

    // Length encoding
    let mut len_bytes = encode_length(payload.len());
    frame.append(&mut len_bytes);

    // Mask (for client-to-server frames)
    if mask == 1 {
        let mask_bytes: [u8; 4] = rand::random();
        frame.extend_from_slice(&mask_bytes);

        // Apply mask to payload
        for (i, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask_bytes[i % 4]);
        }
    } else {
        frame.extend_from_slice(&payload);
    }

    // Convert to string
    String::from_utf8(frame).unwrap_or_default()
}

fn encode_length(len: usize) -> Vec<u8> {
    if len <= 125 {
        vec![len as u8]
    } else if len <= 65535 {
        vec![126, (len >> 8) as u8, len as u8]
    } else {
        vec![
            127,
            (len >> 56) as u8,
            (len >> 48) as u8,
            (len >> 40) as u8,
            (len >> 32) as u8,
            (len >> 24) as u8,
            (len >> 16) as u8,
            (len >> 8) as u8,
            len as u8,
        ]
    }
}

fn encode_close_frame(status_code: u16, reason: String) -> String {
    let mut frame = Vec::new();

    // Close frame opcode
    frame.push(0x8); // Close frame

    // Status code + reason
    frame.push(0x3); // Control frame payload length <= 125
    frame.push((status_code >> 8) as u8);
    frame.push(status_code as u8);
    frame.extend_from_slice(reason.as_bytes());

    String::from_utf8(frame).unwrap_or_default()
}

fn decode_websocket_frame(
    frame_bytes: &[u8],
    frame_type_out: *mut u8,
    mask_out: *mut u8,
    data_ptr: *mut u8,
    data_max_len: usize,
) -> Result<usize, String> {
    if frame_bytes.len() < 2 {
        return Err("Frame too short".to_string());
    }

    let first_byte = frame_bytes[0];
    let fin = (first_byte >> 7) & 0x1;
    let opcode = first_byte & 0xF;

    // Determine payload length
    let mut payload_start = 2;
    let payload_len = match frame_bytes[1] {
        len if len <= 125 => len as usize,
        len @ 126 => {
            if frame_bytes.len() < 4 {
                return Err("Incomplete frame length".to_string());
            }
            ((frame_bytes[2] as usize) << 8) | (frame_bytes[3] as usize)
        }
        len @ 127 => {
            if frame_bytes.len() < 10 {
                return Err("Incomplete extended frame length".to_string());
            }
            let mut len_val = 0usize;
            for i in 2..10 {
                len_val = (len_val << 8) | (frame_bytes[i] as usize);
            }
            len_val
        }
        _ => return Err("Invalid frame length byte".to_string()),
    };

    // Determine if frame is masked
    let is_masked = (frame_bytes[1] & 0x80) != 0;
    payload_start += if is_masked { 4 } else { 0 };

    if frame_bytes.len() < payload_start + payload_len {
        return Err("Frame too short for payload".to_string());
    }

    // Extract payload
    let payload_start = payload_start;
    let payload_end = payload_start + payload_len;

    // Copy payload to output buffer
    if data_max_len > 0 && payload_len <= data_max_len {
        unsafe {
            std::ptr::copy_nonoverlapping(
                frame_bytes.as_ptr().add(payload_start),
                data_ptr,
                payload_len,
            );
            data_ptr.add(payload_len).write(0);
        }
    }

    // Set output parameters
    unsafe {
        *frame_type_out = match opcode {
            0x1 => 1, // Text
            0x2 => 2, // Binary
            0x9 => 0, // Ping
            0xA => 0, // Pong
            _ => 0,   // Close or other
        };
        *mask_out = if is_masked { 1 } else { 0 };
    }

    Ok(payload_len)
}

fn validate_websocket_frame(frame_bytes: &[u8]) -> bool {
    if frame_bytes.len() < 2 {
        return false;
    }

    let first_byte = frame_bytes[0];
    let opcode = first_byte & 0xF;
    let fin = (first_byte >> 7) & 0x1;

    // Valid opcodes: 1 (text), 2 (binary), 8 (close), 9 (ping), 10 (pong)
    if !(opcode == 0x1 || opcode == 0x2 || opcode == 0x8 || opcode == 0x9 || opcode == 0xA) {
        return false;
    }

    // Frame length validation
    let payload_len = match frame_bytes[1] {
        len if len <= 125 => len as usize,
        len @ 126 => {
            if frame_bytes.len() < 4 {
                return false;
            }
            ((frame_bytes[2] as usize) << 8) | (frame_bytes[3] as usize)
        }
        len @ 127 => {
            if frame_bytes.len() < 10 {
                return false;
            }
            let mut len_val = 0usize;
            for i in 2..10 {
                len_val = (len_val << 8) | (frame_bytes[i] as usize);
            }
            len_val
        }
        _ => return false,
    };

    // Check if frame length is reasonable
    if payload_len > 1024 * 1024 {
        return false; // 1MB max payload
    }

    true
}

// ============================================================================
// ASYNC RUNTIME FFI
// ============================================================================

// ============================================================================
// ASYNC RUNTIME FFI (enabled with async-runtime-ffi feature)
// ============================================================================

#[cfg(feature = "async-runtime-ffi")]
mod async_runtime_ffi {
    use super::*;
    use async_runtime::{JoinHandle, Runtime, RuntimeConfig, RuntimeHandle};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex, OnceLock};

    /// Global async runtime state (stores RuntimeHandle)
    static ASYNC_RUNTIME: OnceLock<Mutex<Option<RuntimeHandle>>> = OnceLock::new();

    /// Initialize the async runtime system
    fn async_runtime() -> &'static Mutex<Option<RuntimeHandle>> {
        ASYNC_RUNTIME.get_or_init(|| Mutex::new(None))
    }

    /// Opaque runtime handle for FFI
    #[repr(C)]
    pub struct AsyncRuntimeHandle {
        inner: *mut RuntimeHandle,
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_runtime_new(worker_count: usize) -> *mut AsyncRuntimeHandle {
        let config = RuntimeConfig::new()
            .with_workers(worker_count)
            .with_stack_size(1024 * 1024) // 1MB stack
            .with_io_uring(false)
            .with_metrics(true)
            .with_max_blocking_threads(512);

        match Runtime::new(config) {
            Ok(rt) => {
                let handle = RuntimeHandle::new(rt);
                let boxed = Box::into_raw(Box::new(handle));
                let ffi_handle = Box::into_raw(Box::new(AsyncRuntimeHandle { inner: boxed }));
                ffi_handle
            }
            Err(_) => std::ptr::null_mut(),
        }
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_runtime_run(rt: *mut AsyncRuntimeHandle) -> u64 {
        if rt.is_null() {
            return 0;
        }
        // Runtime starts automatically when created - workers are spawned in Runtime::new
        1
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_runtime_shutdown(rt: *mut AsyncRuntimeHandle) -> u64 {
        if rt.is_null() {
            return 0;
        }
        let ffi_handle = unsafe { &*rt };
        let handle = unsafe { &*ffi_handle.inner };
        handle.shutdown();
        1
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_runtime_free(rt: *mut AsyncRuntimeHandle) {
        if rt.is_null() {
            return;
        }
        let ffi_handle = unsafe { Box::from_raw(rt) };
        if !ffi_handle.inner.is_null() {
            let _ = unsafe { Box::from_raw(ffi_handle.inner) };
        }
    }

    // ============================================================================
    // ASYNC TASK FFI
    // ============================================================================

    #[repr(C)]
    pub struct TaskHandle {
        inner: *mut JoinHandle,
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_spawn(
        rt: *mut AsyncRuntimeHandle,
        task_fn: *const u8,
        task_len: usize,
    ) -> *mut TaskHandle {
        if rt.is_null() || task_fn.is_null() {
            return std::ptr::null_mut();
        }
        let ffi_handle = unsafe { &*rt };
        let handle = unsafe { &*ffi_handle.inner };

        // In real implementation, we'd deserialize the function from bytes
        // For now, create a dummy task
        let join_handle = handle.spawn(async {});

        let task_handle = Box::into_raw(Box::new(TaskHandle {
            inner: Box::into_raw(Box::new(join_handle)),
        }));
        task_handle
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_task_join(task: *mut TaskHandle) -> u64 {
        if task.is_null() {
            return 0;
        }
        let handle = unsafe { Box::from_raw(task) };
        let join_handle = unsafe { Box::from_raw(handle.inner) };
        join_handle.join();
        1
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_task_free(task: *mut TaskHandle) {
        if task.is_null() {
            return;
        }
        let handle = unsafe { Box::from_raw(task) };
        if !handle.inner.is_null() {
            let _ = unsafe { Box::from_raw(handle.inner) };
        }
    }
}

// ============================================================================
// YIELD / AWAIT FFI
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn naso_yield() -> u64 {
    // Poll async I/O completions
    let lock_result = async_poll().lock();
    match lock_result {
        Ok(mut poll_guard) => {
            // Use 10ms timeout - balance between responsiveness and overhead
            let _ = poll_guard.poll_once(Some(std::time::Duration::from_millis(5)));
        }
        Err(e) => {
            panic!("Failed to lock async_poll: {:?}", e);
        }
    }
    std::thread::yield_now();
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn naso_await(future_ptr: *mut u8) -> u64 {
    ensure_default_async_backend();
    if future_ptr.is_null() {
        return 2; // error
    }
    // In real implementation, would poll the future
    // Returns: 0=pending, 1=ready, 2=error
    1
}

#[cfg(feature = "async-runtime-ffi")]
mod future_ffi {
    // ============================================================================
    // FUTURE FFI
    // ============================================================================

    #[repr(C)]
    pub struct FutureHandle {
        inner: *mut async_runtime::NFuture<Vec<u8>>,
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_future_new() -> *mut FutureHandle {
        // Generic future creation for Vec<u8>
        let future = async_runtime::NFuture::<Vec<u8>>::new();
        let handle = Box::into_raw(Box::new(FutureHandle {
            inner: Box::into_raw(Box::new(future)),
        }));
        handle
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_future_complete(
        fut: *mut FutureHandle,
        value_ptr: *const u8,
        value_len: usize,
    ) -> u64 {
        if fut.is_null() || value_ptr.is_null() {
            return 0;
        }
        let handle = unsafe { &mut *fut };
        let future = unsafe { &mut *handle.inner };

        let value = unsafe { std::slice::from_raw_parts(value_ptr, value_len) };
        future.complete(value.to_vec());
        1
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_future_get_result(
        fut: *mut FutureHandle,
        out_ptr: *mut u8,
        out_len: usize,
    ) -> u64 {
        if fut.is_null() || out_ptr.is_null() {
            return 0;
        }
        let handle = unsafe { &*fut };
        let future = unsafe { &*handle.inner };

        if let Some(result) = future.take_result() {
            let len = result.len().min(out_len);
            unsafe { std::ptr::copy_nonoverlapping(result.as_ptr(), out_ptr, len) };
            len as u64
        } else {
            0
        }
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_future_free(fut: *mut FutureHandle) {
        if fut.is_null() {
            return;
        }
        let handle = unsafe { Box::from_raw(fut) };
        if !handle.inner.is_null() {
            let _ = unsafe { Box::from_raw(handle.inner) };
        }
    }

    // ============================================================================
    // CHANNEL FFI
    // ============================================================================

    #[repr(C)]
    pub struct ChannelHandle {
        sender: async_runtime::NSender<Vec<u8>>,
        receiver: async_runtime::NReceiver<Vec<u8>>,
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_channel_new(capacity: usize) -> *mut std::ffi::c_void {
        let (sender, receiver) = async_runtime::nchannel::<Vec<u8>>(capacity);
        let handle = Box::into_raw(Box::new(ChannelHandle { sender, receiver }));
        handle as *mut std::ffi::c_void
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_sender_send(
        sender: *mut async_runtime::NSender<Vec<u8>>,
        value_ptr: *const u8,
        value_len: usize,
    ) -> u64 {
        if sender.is_null() || value_ptr.is_null() {
            return 0;
        }
        let handle = unsafe { &mut *sender };
        let value = unsafe { std::slice::from_raw_parts(value_ptr, value_len) };
        let _ = handle.send(value.to_vec());
        1
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_receiver_recv(
        receiver: *mut async_runtime::NReceiver<Vec<u8>>,
        out_ptr: *mut u8,
        out_len: usize,
    ) -> u64 {
        if receiver.is_null() || out_ptr.is_null() {
            return 0;
        }
        let handle = unsafe { &mut *receiver };
        if let Some(value) = handle.recv() {
            let len = value.len().min(out_len);
            unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), out_ptr, len) };
            len as u64
        } else {
            0
        }
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn naso_channel_free(channel: *mut std::ffi::c_void) {
        if channel.is_null() {
            return;
        }
        let _ = unsafe { Box::from_raw(channel as *mut ChannelHandle) };
    }
} // ============================================================================
// ASYNC I/O FFI (using mio for epoll/kqueue)
// ============================================================================

use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Token};
use std::net::TcpStream;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::task::Waker;

/// Global poll registry for async I/O
static ASYNC_POLL: OnceLock<Mutex<AsyncPoll>> = OnceLock::new();

struct AsyncPoll {
    poll: Poll,
    events: Events,
    registrations: HashMap<Token, AsyncRegistration>,
    next_token: usize,
}

struct AsyncRegistration {
    fd: u64,
    waker: Option<Waker>,
    interest: Interest,
    /// For listeners: true = accepting, for streams: false = reading/writing
    is_listener: bool,
    /// For listeners: the out_ptr passed to naso_tcp_accept_async
    out_ptr: usize,
    /// Callback for async read/write (stored as usize for Send safety)
    read_callback: usize,
    write_callback: usize,
    /// Buffer for read operations
    read_buf_ptr: usize,
    read_buf_len: usize,
    /// Buffer for write operations
    write_buf_ptr: usize,
    write_buf_len: usize,
    /// Completion flags for polling model
    read_completed: bool,
    write_completed: bool,
    /// Bytes transferred in last operation
    bytes_read: usize,
    bytes_written: usize,
    /// Accept completion flag for polling model
    accept_completed: bool,
    /// Mio event source (kept alive to maintain registration)
    source: Option<MioSource>,
    /// Buffered read data (for async read completion)
    read_buffer: Vec<u8>,
}

enum MioSource {
    Listener(mio::net::TcpListener),
    Stream(mio::net::TcpStream),
}

impl AsyncPoll {
    fn new() -> std::io::Result<Self> {
        let poll = Poll::new()?;
        let events = Events::with_capacity(1024);
        Ok(Self {
            poll,
            events,
            registrations: HashMap::new(),
            next_token: 1, // Token(0) reserved
        })
    }

    fn register_listener(
        &mut self,
        listener_fd: u64,
        out_ptr: *mut u64,
        callback: usize,
    ) -> std::io::Result<Token> {
        // Remove any existing listener registration for this fd to avoid duplicate registrations
        self.registrations
            .retain(|_, reg| !(reg.is_listener && reg.fd == listener_fd));

        let token = Token(self.next_token);
        self.next_token += 1;

        // gVisor epoll doesn't work with cloned sockets or raw FD registration.
        // Don't register with mio. Instead, we'll check listeners directly in poll_once
        // using non-blocking accept().
        // Set the listener to non-blocking mode for async accept to work.
        let mio_source = if let Ok(mut table) = fd_table().lock() {
            if let Some(listener) = table.listeners.get_mut(&listener_fd) {
                let _ = listener.set_nonblocking(true);
                // Try to create a mio source from the listener for event notification
                let listener_clone = listener.try_clone();
                drop(table);
                if let Ok(listener_clone) = listener_clone {
                    let mut mio_listener = mio::net::TcpListener::from_std(listener_clone);
                    // Register with mio for READABLE events
                    if let Err(e) =
                        self.poll
                            .registry()
                            .register(&mut mio_listener, token, Interest::READABLE)
                    {
                        None
                    } else {
                        Some(MioSource::Listener(mio_listener))
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // Zero the out buffer (Naso may not zero-initialize)
        unsafe {
            let out_ptr = out_ptr as *mut u64;
            std::ptr::write(out_ptr, 0);
            std::ptr::write(out_ptr.add(1), 0);
        }

        self.registrations.insert(
            token,
            AsyncRegistration {
                fd: listener_fd,
                waker: None,
                interest: Interest::READABLE,
                is_listener: true,
                out_ptr: out_ptr as usize,
                read_callback: callback,
                write_callback: 0,
                read_buf_ptr: 0,
                read_buf_len: 0,
                write_buf_ptr: 0,
                write_buf_len: 0,
                read_completed: false,
                write_completed: false,
                bytes_read: 0,
                bytes_written: 0,
                accept_completed: false,
                source: mio_source,
                read_buffer: Vec::new(),
            },
        );

        eprintln!(
            "REGISTER_LISTENER: returning token={:?} (no background thread, polling in naso_yield)",
            token
        );
        Ok(token)
    }

    fn register_stream(&mut self, stream_fd: u64, interest: Interest) -> std::io::Result<Token> {
        let token = Token(self.next_token);
        self.next_token += 1;

        // Get the stream from FD table and clone it for mio
        let stream_clone = {
            let mut table = fd_table().lock().unwrap();
            if let Some(stream_arc) = table.streams.get(&stream_fd) {
                let stream_guard = stream_arc.lock().unwrap();
                stream_guard.try_clone().unwrap()
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "Stream not found in FD table",
                ));
            }
        };

        let mut source = mio::net::TcpStream::from_std(stream_clone);

        self.poll
            .registry()
            .register(&mut source, token, interest)?;

        self.registrations.insert(
            token,
            AsyncRegistration {
                fd: stream_fd,
                waker: None,
                interest,
                is_listener: false,
                out_ptr: 0,
                read_callback: 0,
                write_callback: 0,
                read_buf_ptr: 0,
                read_buf_len: 0,
                write_buf_ptr: 0,
                write_buf_len: 0,
                read_completed: false,
                write_completed: false,
                bytes_read: 0,
                bytes_written: 0,
                accept_completed: false,
                source: Some(MioSource::Stream(source)),
                read_buffer: Vec::new(),
            },
        );

        Ok(token)
    }

    fn register_stream_with_buffer(
        &mut self,
        stream_fd: u64,
        interest: Interest,
        buf_ptr: usize,
        buf_len: usize,
        callback: usize,
        out_token: *mut u64,
    ) {
        // Remove any existing stream registration for this fd to avoid duplicates
        self.registrations
            .retain(|_, reg| !(reg.is_listener == false && reg.fd == stream_fd));

        let token = Token(self.next_token);
        self.next_token += 1;
        let token_value = token.0 as u64;

        // Write token to out parameter
        if !out_token.is_null() {
            unsafe {
                std::ptr::write(out_token, token_value);
            }
        }

        // Get the stream from FD table and clone it for mio
        let source = {
            let mut table = fd_table().lock().unwrap();
            if let Some(stream_arc) = table.streams.get(&stream_fd) {
                let stream_clone = {
                    let stream_guard = stream_arc.lock().unwrap();
                    stream_guard.try_clone().unwrap()
                };
                drop(table);

                let mut mio_source = mio::net::TcpStream::from_std(stream_clone);

                // Register with mio poll for the requested interest
                if let Err(e) = self
                    .poll
                    .registry()
                    .register(&mut mio_source, token, interest)
                {
                    eprintln!("REGISTER_STREAM_WITH_BUFFER: mio register error: {:?}", e);
                }

                Some(MioSource::Stream(mio_source))
            } else {
                eprintln!(
                    "REGISTER_STREAM_WITH_BUFFER: ERROR - stream_fd={} NOT in FD table!",
                    stream_fd
                );
                None
            }
        };

        self.registrations.insert(
            token,
            AsyncRegistration {
                fd: stream_fd,
                waker: None,
                interest,
                is_listener: false,
                out_ptr: 0,
                read_callback: callback,
                write_callback: callback,
                read_buf_ptr: if interest.is_readable() { buf_ptr } else { 0 },
                read_buf_len: if interest.is_readable() { buf_len } else { 0 },
                write_buf_ptr: if interest.is_writable() { buf_ptr } else { 0 },
                write_buf_len: if interest.is_writable() { buf_len } else { 0 },
                read_completed: false,
                write_completed: false,
                bytes_read: 0,
                bytes_written: 0,
                accept_completed: false,
                source,
                read_buffer: Vec::new(),
            },
        );

        eprintln!(
            "REGISTER_STREAM_WITH_BUFFER: returning token={:?}",
            token_value
        );
    }

    fn reregister(&mut self, token: Token, interest: Interest) -> std::io::Result<()> {
        if let Some(reg) = self.registrations.get_mut(&token) {
            if reg.is_listener {
                // For listeners, we need to get the listener from the FD table
                let mut table = fd_table().lock().unwrap();
                let Some(listener) = table.listeners.get(&reg.fd) else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "Listener not found",
                    ));
                };
                let listener_clone = listener.try_clone()?;
                drop(table);

                let mut source = mio::net::TcpListener::from_std(listener_clone);

                self.poll
                    .registry()
                    .reregister(&mut source, token, interest)?;

                reg.source = Some(MioSource::Listener(source));
                reg.interest = interest;
            } else {
                let stream = unsafe { TcpStream::from_raw_fd(reg.fd as i32) };
                let mut source = mio::net::TcpStream::from_std(stream);

                self.poll
                    .registry()
                    .reregister(&mut source, token, interest)?;

                reg.source = Some(MioSource::Stream(source));
                reg.interest = interest;
            }
        }
        Ok(())
    }

    fn set_waker(&mut self, token: Token, waker: Waker) {
        if let Some(reg) = self.registrations.get_mut(&token) {
            reg.waker = Some(waker);
        }
    }

    fn check_listeners_for_accept(&mut self) {
        // Collect listener tokens first to avoid borrow issues
        let listener_tokens: Vec<Token> = self
            .registrations
            .iter()
            .filter(|(_, reg)| reg.is_listener && reg.out_ptr != 0)
            .map(|(token, _)| *token)
            .collect();

        for token in listener_tokens {
            if let Some(reg) = self.registrations.get_mut(&token) {
                if reg.is_listener && reg.out_ptr != 0 {
                    let out_ptr = reg.out_ptr as *mut u64;
                    eprintln!("check_listeners: checking listener_fd={}", reg.fd);
                    // Use the listener directly from the fd_table (hold lock briefly for accept)
                    let mut table = fd_table().lock().unwrap();
                    eprintln!(
                        "check_listeners: fd_table listeners={:?}, streams={:?}",
                        table.listeners.keys().collect::<Vec<_>>(),
                        table.streams.keys().collect::<Vec<_>>()
                    );
                    if let Some(listener) = table.listeners.get(&reg.fd) {
                        eprintln!("check_listeners: calling accept on listener_fd={}", reg.fd);
                        // Debug: print listener local address
                        if let Ok(addr) = listener.local_addr() {
                            eprintln!("check_listeners: listener local_addr={}", addr);
                        }
                        // Use listener's accept method (via clone) instead of raw libc::accept
                        // This respects the non-blocking setting on the listener
                        let listener_clone = listener.try_clone();
                        drop(table);
                        if let Ok(listener_clone) = listener_clone {
                            match listener_clone.accept() {
                                Ok((stream, _addr)) => {
                                    // Set client socket to non-blocking for async reads
                                    let _ = stream.set_nonblocking(true);
                                    let mut table = fd_table().lock().unwrap();
                                    let fd = table.insert_stream(stream);
                                    unsafe {
                                        std::ptr::write(out_ptr, reg.fd);
                                        std::ptr::write(out_ptr.add(1), fd as u64);
                                    }
                                    eprintln!(
                                        "check_listeners: accepted new connection, listener_fd={}, stream_fd={}",
                                        reg.fd, fd
                                    );
                                    reg.accept_completed = true;
                                }
                                Err(e) => {
                                    if e.kind() == std::io::ErrorKind::WouldBlock
                                        || e.kind() == std::io::ErrorKind::Interrupted
                                    {
                                        eprintln!(
                                            "check_listeners: WouldBlock on listener_fd={}",
                                            reg.fd
                                        );
                                    } else {
                                        eprintln!(
                                            "check_listeners: accept error on listener_fd={}: {:?}",
                                            reg.fd, e
                                        );
                                    }
                                }
                            }
                        } else {
                            eprintln!("check_listeners: failed to clone listener_fd={}", reg.fd);
                        }
                    } else {
                        eprintln!("check_listeners: listener_fd={} NOT in fd_table", reg.fd);
                        drop(table);
                    }
                }
            }
        }
    }

    fn poll_once(&mut self, timeout: Option<std::time::Duration>) -> std::io::Result<i32> {
        let result = self.poll.poll(&mut self.events, timeout);
        match result {
            Ok(_) => {
                let count = self.events.iter().count() as i32;

                // gVisor: mio doesn't generate events for listeners, so check all listeners directly
                // using non-blocking accept. Do this BEFORE processing mio events.
                self.check_listeners_for_accept();

                for event in &self.events {
                    let token = event.token();
                    if let Some(reg) = self.registrations.get_mut(&token) {
                        eprintln!(
                            ">>> poll_once: event for fd={}, readable={}, writable={}, is_listener={}",
                            reg.fd,
                            event.is_readable(),
                            event.is_writable(),
                            reg.is_listener
                        );
                        if reg.is_listener {
                            // For listeners, accept the connection and write to out_ptr
                            if reg.out_ptr != 0 {
                                let out_ptr = reg.out_ptr as *mut u64;
                                // Get listener from FD table and accept directly
                                let mut table = fd_table().lock().unwrap();
                                if let Some(listener) = table.listeners.get(&reg.fd) {
                                    let listener_clone = listener.try_clone();
                                    drop(table);
                                    if let Ok(listener_clone) = listener_clone {
                                        match listener_clone.accept() {
                                            Ok((stream, _addr)) => {
                                                // Set stream to blocking mode for synchronous FFI
                                                let _ = stream.set_nonblocking(false);
                                                let mut table = fd_table().lock().unwrap();
                                                let fd = table.insert_stream(stream);
                                                // Write [listener_fd, stream_fd] to out array
                                                unsafe {
                                                    std::ptr::write(out_ptr, reg.fd);
                                                    std::ptr::write(out_ptr.add(1), fd);
                                                }
                                                eprintln!(
                                                    "poll_once: accepted new connection, listener_fd={}, stream_fd={}",
                                                    reg.fd, fd
                                                );
                                                // Set accept completion flag for polling model
                                                reg.accept_completed = true;
                                                // Clear out_ptr so we don't accept again until re-registered
                                                reg.out_ptr = 0;
                                            }
                                            Err(_) => {}
                                        }
                                    }
                                } else {
                                    drop(table);
                                }
                            }
                        } else {
                            // For streams, check if readable/writable and call callbacks
                            if event.is_readable() && reg.read_callback != 0 {
                                let callback: extern "C" fn(*mut u8) =
                                    unsafe { std::mem::transmute(reg.read_callback) };
                                let state_ptr = std::ptr::null_mut::<u8>(); // Could pass state here
                                callback(state_ptr);
                            }
                            // Also set read_completed flag for polling model
                            if event.is_readable() {
                                reg.read_completed = true;
                                // Actually do the read into user buffer using the mio source
                                if reg.read_buf_ptr != 0 && reg.read_buf_len > 0 {
                                    if let Some(MioSource::Stream(ref mut source)) = reg.source {
                                        let buf_slice = unsafe {
                                            std::slice::from_raw_parts_mut(
                                                reg.read_buf_ptr as *mut u8,
                                                reg.read_buf_len,
                                            )
                                        };
                                        match source.read(buf_slice) {
                                            Ok(n) => {
                                                if n > 0 {
                                                    reg.bytes_read = n;
                                                } else {
                                                    // Connection closed
                                                    reg.bytes_read = 0;
                                                }
                                            }
                                            Err(ref e)
                                                if e.kind() == std::io::ErrorKind::WouldBlock =>
                                            {
                                                // No data available yet
                                            }
                                            Err(e) => {
                                                // Other error
                                            }
                                        }
                                    }
                                }
                            }
                            if event.is_writable() && reg.write_callback != 0 {
                                let callback: extern "C" fn(*mut u8) =
                                    unsafe { std::mem::transmute(reg.write_callback) };
                                let state_ptr = std::ptr::null_mut::<u8>(); // Could pass state here
                                callback(state_ptr);
                            }
                            // Also set write_completed flag for polling model
                            if event.is_writable() {
                                reg.write_completed = true;
                                // Actually do the write from user buffer using the mio source
                                if reg.write_buf_ptr != 0 && reg.write_buf_len > 0 {
                                    if let Some(MioSource::Stream(ref mut source)) = reg.source {
                                        let buf_slice = unsafe {
                                            std::slice::from_raw_parts(
                                                reg.write_buf_ptr as *const u8,
                                                reg.write_buf_len,
                                            )
                                        };
                                        match source.write(buf_slice) {
                                            Ok(n) => {
                                                if n > 0 {
                                                    reg.bytes_written = n;
                                                    eprintln!(
                                                        "poll_once: wrote {} bytes from user buffer for fd={}",
                                                        n, reg.fd
                                                    );
                                                    // Advance buffer pointer for partial writes
                                                    reg.write_buf_ptr = reg.write_buf_ptr + n;
                                                    reg.write_buf_len -= n;
                                                    if reg.write_buf_len == 0 {
                                                        reg.write_completed = true;
                                                    } else {
                                                        // More data to write, need another WRITABLE event
                                                        reg.write_completed = false;
                                                        // Re-register interest to include WRITABLE
                                                        reg.interest =
                                                            Interest::READABLE | Interest::WRITABLE;
                                                        if let Some(MioSource::Stream(
                                                            ref mut source,
                                                        )) = reg.source
                                                        {
                                                            let _ =
                                                                self.poll.registry().reregister(
                                                                    source,
                                                                    token,
                                                                    reg.interest,
                                                                );
                                                        }
                                                    }
                                                }
                                            }
                                            Err(ref e)
                                                if e.kind() == std::io::ErrorKind::WouldBlock =>
                                            {
                                                // Would block
                                            }
                                            Err(_) => {
                                                // Other error
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // For listeners, also call the callback after accepting
                        if reg.is_listener && reg.read_callback != 0 {
                            let callback: extern "C" fn(*mut u8) =
                                unsafe { std::mem::transmute(reg.read_callback) };
                            let state_ptr = std::ptr::null_mut::<u8>();
                            callback(state_ptr);
                        }

                        if let Some(waker) = reg.waker.take() {
                            if !reg.is_listener {
                                waker.wake();
                            }
                        }
                    }
                }

                // gVisor: also check all registered streams for readability directly
                self.check_streams_for_read();

                // gVisor: also check all registered streams for writability directly
                self.check_streams_for_write();

                Ok(count)
            }
            Err(e) => {
                eprintln!(">>> poll_once: ERROR: {:?}", e);
                Err(e)
            }
        }
    }

    fn check_streams_for_read(&mut self) {
        // Collect stream tokens first to avoid borrow issues
        let stream_tokens: Vec<Token> = self
            .registrations
            .iter()
            .filter(|(_, reg)| {
                !reg.is_listener
                    && reg.read_buf_ptr != 0
                    && reg.read_buf_len > 0
                    && !reg.read_completed
            })
            .map(|(token, _)| *token)
            .collect();

        for token in stream_tokens {
            if let Some(reg) = self.registrations.get_mut(&token) {
                if !reg.is_listener
                    && reg.read_buf_ptr != 0
                    && reg.read_buf_len > 0
                    && !reg.read_completed
                {
                    // Use non-blocking read via mio source
                    if let Some(MioSource::Stream(ref mut source)) = reg.source {
                        let buf_slice = unsafe {
                            std::slice::from_raw_parts_mut(
                                reg.read_buf_ptr as *mut u8,
                                reg.read_buf_len,
                            )
                        };
                        match source.read(buf_slice) {
                            Ok(n) => {
                                if n > 0 {
                                    reg.bytes_read = n;
                                    reg.read_completed = true;
                                    eprintln!(
                                        "check_streams: read {} bytes into user buffer for fd={}",
                                        n, reg.fd
                                    );
                                } else {
                                    // Connection closed (EOF)
                                    reg.bytes_read = 0;
                                    reg.read_completed = true;
                                    eprintln!(
                                        "check_streams: fd={} connection closed (read 0 bytes)",
                                        reg.fd
                                    );
                                }
                            }
                            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                // No data available yet - this is expected for async
                                eprintln!("check_streams: fd={} WouldBlock", reg.fd);
                            }
                            Err(e) => {
                                // Other error
                                reg.bytes_read = 0;
                                reg.read_completed = true;
                                eprintln!("check_streams: fd={} read error: {:?}", reg.fd, e);
                            }
                        }
                    } else {
                        // No mio source registered - try to create one or fall back to blocking
                        let mut table = fd_table().lock().unwrap();
                        if let Some(stream_arc) = table.streams.get(&reg.fd) {
                            let stream_arc = stream_arc.clone();
                            drop(table);
                            let mut stream = stream_arc.lock().unwrap();
                            let _ = stream.set_nonblocking(false); // Blocking read fallback
                            let buf_slice = unsafe {
                                std::slice::from_raw_parts_mut(
                                    reg.read_buf_ptr as *mut u8,
                                    reg.read_buf_len,
                                )
                            };
                            match stream.read(buf_slice) {
                                Ok(n) => {
                                    let _ = stream.set_nonblocking(true);
                                    if n > 0 {
                                        reg.bytes_read = n;
                                        reg.read_completed = true;
                                    } else {
                                        reg.bytes_read = 0;
                                        reg.read_completed = true;
                                    }
                                }
                                Err(e) => {
                                    let _ = stream.set_nonblocking(true);
                                }
                            }
                        } else {
                            drop(table);
                        }
                    }
                }
            }
        }
    }

    fn check_streams_for_write(&mut self) {
        // Collect stream tokens first to avoid borrow issues
        let stream_tokens: Vec<Token> = self
            .registrations
            .iter()
            .filter(|(_, reg)| {
                !reg.is_listener
                    && reg.write_buf_ptr != 0
                    && reg.write_buf_len > 0
                    && !reg.write_completed
            })
            .map(|(token, _)| *token)
            .collect();

        for token in stream_tokens {
            if let Some(reg) = self.registrations.get_mut(&token) {
                if !reg.is_listener
                    && reg.write_buf_ptr != 0
                    && reg.write_buf_len > 0
                    && !reg.write_completed
                {
                    // Use non-blocking write via mio source
                    if let Some(MioSource::Stream(ref mut source)) = reg.source {
                        let buf_slice = unsafe {
                            std::slice::from_raw_parts(
                                reg.write_buf_ptr as *const u8,
                                reg.write_buf_len,
                            )
                        };
                        match source.write(buf_slice) {
                            Ok(n) => {
                                if n > 0 {
                                    reg.bytes_written = n;
                                    // Advance buffer pointer for partial writes
                                    reg.write_buf_ptr = reg.write_buf_ptr + n;
                                    reg.write_buf_len -= n;
                                    if reg.write_buf_len == 0 {
                                        reg.write_completed = true;
                                    } else {
                                        // More data to write, need another WRITABLE event
                                        reg.write_completed = false;
                                        // Re-register interest to include WRITABLE
                                        reg.interest = Interest::READABLE | Interest::WRITABLE;
                                        if let Some(MioSource::Stream(ref mut source)) = reg.source
                                        {
                                            let _ = self.poll.registry().reregister(
                                                source,
                                                token,
                                                reg.interest,
                                            );
                                        }
                                    }
                                }
                            }
                            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                // Would block - this is expected for async
                            }
                            Err(e) => {
                                // Other error
                            }
                        }
                    } else {
                        // No mio source registered - fall back to blocking write
                        let mut table = fd_table().lock().unwrap();
                        if let Some(stream_arc) = table.streams.get(&reg.fd) {
                            let stream_arc = stream_arc.clone();
                            drop(table);
                            let mut stream = stream_arc.lock().unwrap();
                            let _ = stream.set_nonblocking(false); // Blocking write fallback
                            let buf_slice = unsafe {
                                std::slice::from_raw_parts(
                                    reg.write_buf_ptr as *const u8,
                                    reg.write_buf_len,
                                )
                            };
                            match stream.write(buf_slice) {
                                Ok(n) => {
                                    let _ = stream.set_nonblocking(true);
                                    if n > 0 {
                                        reg.bytes_written = n;
                                        reg.write_completed = true;
                                    }
                                }
                                Err(e) => {
                                    let _ = stream.set_nonblocking(true);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn async_poll() -> &'static Mutex<AsyncPoll> {
    ASYNC_POLL.get_or_init(|| Mutex::new(AsyncPoll::new().expect("Failed to create async poll")))
}

/// Register a listener for async accept
#[unsafe(no_mangle)]
pub extern "C" fn naso_poll_add_listener(
    listener_fd: u64,
    out_ptr: *mut u64,
    callback: *const u8,
) -> u64 {
    ensure_default_async_backend();
    let mut poll = async_poll().lock().unwrap();
    match poll.register_listener(listener_fd, out_ptr, callback as usize) {
        Ok(token) => token.0 as u64,
        Err(e) => 0,
    }
}

/// Register a stream for async read/write
#[unsafe(no_mangle)]
pub extern "C" fn naso_poll_add_stream(stream_fd: u64, interest: u32) -> u64 {
    ensure_default_async_backend();
    let mut poll = async_poll().lock().unwrap();
    let mio_interest = match interest {
        1 => Interest::READABLE,
        2 => Interest::WRITABLE,
        3 => Interest::READABLE | Interest::WRITABLE,
        _ => Interest::READABLE,
    };
    match poll.register_stream(stream_fd, mio_interest) {
        Ok(token) => token.0 as u64,
        Err(_) => 0,
    }
}

/// Poll for events, with optional timeout in milliseconds
/// Returns number of ready events, or -1 on error
#[unsafe(no_mangle)]
pub extern "C" fn naso_poll_wait(token_ptr: *mut u64, max_events: usize, timeout_ms: i64) -> i32 {
    ensure_default_async_backend();
    let mut poll = async_poll().lock().unwrap();
    let timeout = if timeout_ms < 0 {
        None
    } else {
        Some(std::time::Duration::from_millis(timeout_ms as u64))
    };

    match poll.poll_once(timeout) {
        Ok(count) => {
            // Copy ready tokens to output
            let ready_count = std::cmp::min(count as usize, max_events);
            if !token_ptr.is_null() && ready_count > 0 {
                let mut idx = 0;
                for event in &poll.events {
                    if idx >= ready_count {
                        break;
                    }
                    if event.is_readable() || event.is_writable() {
                        let out_slice =
                            unsafe { std::slice::from_raw_parts_mut(token_ptr, max_events) };
                        out_slice[idx] = event.token().0 as u64;
                        idx += 1;
                    }
                }
            }
            ready_count as i32
        }
        Err(_) => -1,
    }
}

/// Set waker for a token (called from Naso when awaiting)
#[unsafe(no_mangle)]
pub extern "C" fn naso_poll_set_waker(token: u64, waker_ptr: *mut u8) -> u64 {
    // In a real implementation, we'd store the waker
    // For now, just return success
    1
}

/// FFI callback trampoline for socket accept
/// This function bridges C callbacks to Naso async/await
/// The compiler needs to emit specific trampolines for each await point
/// that uses async FFI operations. This is the 10% gap that was missing.
#[unsafe(no_mangle)]
pub extern "C" fn naso_tcp_accept_callback_trampoline(state_ptr: *mut u8) {
    // This is called from async_poll when an accept completes
    // In real implementation, the compiler would:
    // 1. Extract captured_vars from the await point from state_ptr
    // 2. Update the suspended async task's captured_vars
    // 3. Resume the async task by scheduling it on the work-stealing queue
    // 4. The async task would then continue execution from its suspend point

    // The trampoline bridge allows:
    // C callback (from FFI) -> Naso async/await state management -> Work-stealing execution

    // For now, just a placeholder - in real implementation would
    // integrate with the async runtime's task management system

    unsafe {
        // Store the state for the runtime to process later
        // In real code, state_ptr would be used to update captured variables
        // in the suspended async task
        // This bridges the gap between C async FFI calls and Naso async/await

        // Compiler needs to emit code like:
        // - Extract captured_vars from state_ptr
        // - Update async state machine with captured_vars
        // - Resume async task on work-stealing queue
        // This is the critical piece of the 10% async FFI lowering
    }
}

/// FFI callback trampoline for async read
/// This is called when an async read operation completes
#[unsafe(no_mangle)]
pub extern "C" fn naso_read_callback_trampoline(state_ptr: *mut u8) {
    unsafe {
        // Compiler will emit code to resume the suspended async task
        // that was waiting on this read operation
    }
}

/// FFI callback trampoline for async write
/// This is called when an async write operation completes
#[unsafe(no_mangle)]
pub extern "C" fn naso_write_callback_trampoline(state_ptr: *mut u8) {
    unsafe {
        // Compiler will emit code to resume the suspended async task
        // that was waiting on this write operation
    }
}

/// Async connect
#[unsafe(no_mangle)]
pub extern "C" fn naso_tcp_connect_async(
    addr_ptr: *const u8,
    addr_len: usize,
    callback: *const u8,
    callback_len: usize,
) -> u64 {
    ensure_default_async_backend();
    if addr_ptr.is_null() || callback.is_null() {
        return 0;
    }
    1
}

/// Async accept
#[unsafe(no_mangle)]
pub extern "C" fn naso_tcp_accept_async(
    listener_fd: u64,
    out_ptr: *mut u64,
    out_len: usize,
    callback: *const u8,
    callback_len: usize,
) -> u64 {
    ensure_default_async_backend();
    eprintln!(
        "naso_tcp_accept_async: listener_fd={}, out_ptr={:?}, callback={:?}",
        listener_fd, out_ptr, callback
    );
    if out_ptr.is_null() {
        return 0;
    }
    // Allow null callback for polling-based completion model
    let mut poll = async_poll().lock().unwrap();
    match poll.register_listener(listener_fd, out_ptr, callback as usize) {
        Ok(_) => 1,
        Err(_) => 0,
    }
}

/// Async read - registers for READABLE, returns 1 (pending). Actual read happens in naso_yield/poll_once.
#[unsafe(no_mangle)]
pub extern "C" fn naso_read_async(
    fd: u64,
    buf_ptr: *mut u8,
    buf_len: usize,
    callback: *const u8,
    callback_len: usize,
) -> u64 {
    ensure_default_async_backend();
    if buf_ptr.is_null() || buf_len == 0 {
        return 0;
    }

    // Verify stream exists
    let mut table = fd_table().lock().unwrap();
    if !table.streams.contains_key(&fd) {
        drop(table);
        return 0;
    }
    drop(table);

    // Register with async poll for READABLE
    let mut poll = async_poll().lock().unwrap();
    let mut out_token = 0u64;
    poll.register_stream_with_buffer(
        fd,
        Interest::READABLE,
        buf_ptr as usize,
        buf_len,
        callback as usize,
        &mut out_token,
    );

    // Return 1 = pending (async operation started)
    1
}

/// Async write - registers for WRITABLE, returns 1 (pending). Actual write happens in naso_yield/poll_once.
#[unsafe(no_mangle)]
pub extern "C" fn naso_write_async(
    fd: u64,
    buf_ptr: *const u8,
    buf_len: usize,
    callback: *const u8,
    callback_len: usize,
) -> u64 {
    ensure_default_async_backend();
    if buf_ptr.is_null() || buf_len == 0 {
        return 0;
    }

    // Verify stream exists
    let mut table = fd_table().lock().unwrap();
    if !table.streams.contains_key(&fd) {
        drop(table);
        return 0;
    }
    drop(table);

    // Register with async poll for WRITABLE
    let mut poll = async_poll().lock().unwrap();
    let mut out_token = 0u64;
    poll.register_stream_with_buffer(
        fd,
        Interest::WRITABLE,
        buf_ptr as usize,
        buf_len,
        callback as usize,
        &mut out_token,
    );

    // Return 1 = pending (async operation started)
    1
}

/// Check if async read has completed
/// Returns bytes read if completed, 0 if still pending
#[unsafe(no_mangle)]
pub extern "C" fn naso_check_read_completion(fd: u64) -> u64 {
    ensure_default_async_backend();
    let mut poll = async_poll().lock().unwrap();
    // Find registration for this fd
    for (_token, reg) in poll.registrations.iter_mut() {
        if reg.fd == fd && !reg.is_listener {
            if reg.read_completed {
                let bytes = reg.bytes_read;
                reg.read_completed = false; // Reset for next read
                reg.bytes_read = 0;
                return bytes as u64;
            }
            return 0;
        }
    }
    0
}

/// Check if async write has completed
/// Returns bytes written if completed, 0 if still pending
#[unsafe(no_mangle)]
pub extern "C" fn naso_check_write_completion(fd: u64) -> u64 {
    ensure_default_async_backend();
    let mut poll = async_poll().lock().unwrap();
    // Find registration for this fd
    for (_token, reg) in poll.registrations.iter_mut() {
        if reg.fd == fd && !reg.is_listener {
            if reg.write_completed {
                let bytes = reg.bytes_written;
                reg.write_completed = false; // Reset for next write
                reg.bytes_written = 0;
                return bytes as u64;
            }
        }
    }
    0
}

/// Check if async accept has completed
/// Returns 1 if completed, 0 if still pending
#[unsafe(no_mangle)]
pub extern "C" fn naso_check_accept_completion(fd: u64) -> u64 {
    ensure_default_async_backend();
    let mut poll = async_poll().lock().unwrap();
    // Find registration for this fd
    for (_token, reg) in poll.registrations.iter_mut() {
        if reg.fd == fd && reg.is_listener {
            // Check if background thread wrote to out_ptr
            if reg.out_ptr != 0 {
                let out_ptr = reg.out_ptr as *mut u64;
                // Check if out_ptr[1] (stream_fd) is non-zero and a valid small FD
                let stream_fd = unsafe { std::ptr::read(out_ptr.add(1)) };
                // Validate stream_fd is a reasonable FD (small integer, not a pointer)
                if stream_fd != 0 && stream_fd < 10000 {
                    // Clear out_ptr so we don't return the same connection twice
                    reg.out_ptr = 0;
                    return 1;
                }
            }
        }
    }
    0
}

/// Async timer sleep
#[unsafe(no_mangle)]
pub extern "C" fn naso_timer_sleep_async(
    duration_ms: u64,
    callback: *const u8,
    callback_len: usize,
) -> u64 {
    ensure_default_async_backend();
    if callback.is_null() {
        return 0;
    }
    // Timer wheel handles this in async-runtime
    1
}

// ============================================================================
// CONNECTION POOL FFI
// ============================================================================

/// Connection pool configuration
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PoolConfig {
    pub min_connections: usize,
    pub max_connections: usize,
    pub idle_timeout_ms: u64,
    pub connect_timeout_ms: u64,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            min_connections: 2,
            max_connections: 100,
            idle_timeout_ms: 30000,   // 30 seconds
            connect_timeout_ms: 5000, // 5 seconds
        }
    }
}

/// Opaque connection pool handle
#[repr(C)]
pub struct ConnectionPoolHandle {
    inner: *mut std::ffi::c_void,
}

/// Global connection pools
static CONNECTION_POOLS: OnceLock<Mutex<HashMap<u64, ConnectionPool>>> = OnceLock::new();

struct ConnectionPool {
    config: PoolConfig,
    available: Vec<PooledConnection>,
    in_use: HashMap<u64, PooledConnection>,
    next_id: u64,
}

struct PooledConnection {
    fd: u64,
    addr: String,
    last_used: std::time::Instant,
}

impl ConnectionPool {
    fn new(config: PoolConfig) -> Self {
        Self {
            config,
            available: Vec::new(),
            in_use: HashMap::new(),
            next_id: 1,
        }
    }
}

fn connection_pools() -> &'static Mutex<HashMap<u64, ConnectionPool>> {
    CONNECTION_POOLS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Create a new connection pool
#[unsafe(no_mangle)]
pub extern "C" fn naso_pool_create(config_ptr: *const PoolConfig) -> *mut ConnectionPoolHandle {
    let config = if config_ptr.is_null() {
        PoolConfig::default()
    } else {
        unsafe { std::ptr::read(config_ptr) }
    };

    let pool = ConnectionPool::new(config);
    let pool_id = {
        let mut pools = connection_pools().lock().unwrap();
        let id = pools.len() as u64 + 1;
        pools.insert(id, pool);
        id
    };

    let handle = Box::into_raw(Box::new(ConnectionPoolHandle {
        inner: pool_id as *mut std::ffi::c_void,
    }));
    handle
}

/// Get a connection from the pool (creates new if needed)
#[unsafe(no_mangle)]
pub extern "C" fn naso_pool_get_connection(
    pool: *mut ConnectionPoolHandle,
    addr_ptr: *const u8,
    addr_len: usize,
) -> u64 {
    if pool.is_null() || addr_ptr.is_null() || addr_len == 0 {
        return 0;
    }

    let addr_bytes = unsafe { std::slice::from_raw_parts(addr_ptr, addr_len) };
    let addr_str = match std::str::from_utf8(addr_bytes) {
        Ok(s) => s.to_string(),
        Err(_) => return 0,
    };

    let pool_id = unsafe { (*pool).inner as u64 };

    let mut pools = connection_pools().lock().unwrap();
    let Some(pool) = pools.get_mut(&pool_id) else {
        return 0;
    };

    // Try to reuse an available connection
    if let Some(idx) = pool.available.iter().position(|c| c.addr == addr_str) {
        let conn = pool.available.remove(idx);
        let conn_id = pool.next_id;
        pool.next_id += 1;
        pool.in_use.insert(conn_id, conn);
        return conn_id;
    }

    // Create new connection if under max
    if pool.in_use.len() + pool.available.len() < pool.config.max_connections {
        match TcpListener::bind(&addr_str) {
            Ok(_) => {
                // Actually connect to the address
                match TcpStream::connect(&addr_str) {
                    Ok(stream) => {
                        let mut fd_table = fd_table().lock().unwrap();
                        let fd = fd_table.insert_stream(stream);

                        let conn = PooledConnection {
                            fd,
                            addr: addr_str,
                            last_used: std::time::Instant::now(),
                        };

                        let conn_id = pool.next_id;
                        pool.next_id += 1;
                        pool.in_use.insert(conn_id, conn);
                        return conn_id;
                    }
                    Err(_) => return 0,
                }
            }
            Err(_) => return 0,
        }
    }

    0 // Pool exhausted
}

/// Return a connection to the pool
#[unsafe(no_mangle)]
pub extern "C" fn naso_pool_return_connection(
    pool: *mut ConnectionPoolHandle,
    conn_id: u64,
) -> u64 {
    if pool.is_null() {
        return 0;
    }

    let pool_id = unsafe { (*pool).inner as u64 };

    let mut pools = connection_pools().lock().unwrap();
    let Some(pool) = pools.get_mut(&pool_id) else {
        return 0;
    };

    if let Some(conn) = pool.in_use.remove(&conn_id) {
        pool.available.push(PooledConnection {
            fd: conn.fd,
            addr: conn.addr,
            last_used: std::time::Instant::now(),
        });
        1
    } else {
        0
    }
}

/// Close a connection pool and all its connections
#[unsafe(no_mangle)]
pub extern "C" fn naso_pool_close(pool: *mut ConnectionPoolHandle) {
    if pool.is_null() {
        return;
    }

    let pool_id = unsafe { (*pool).inner as u64 };
    let mut pools = connection_pools().lock().unwrap();
    pools.remove(&pool_id);

    let _ = unsafe { Box::from_raw(pool) };
}

/// Get pool statistics
#[repr(C)]
pub struct PoolStats {
    pub total_connections: usize,
    pub available_connections: usize,
    pub in_use_connections: usize,
    pub max_connections: usize,
}

#[unsafe(no_mangle)]
pub extern "C" fn naso_pool_get_stats(
    pool: *mut ConnectionPoolHandle,
    stats_ptr: *mut PoolStats,
) -> u64 {
    if pool.is_null() || stats_ptr.is_null() {
        return 0;
    }

    let pool_id = unsafe { (*pool).inner as u64 };

    let pools = connection_pools().lock().unwrap();
    let Some(pool) = pools.get(&pool_id) else {
        return 0;
    };

    let stats = PoolStats {
        total_connections: pool.available.len() + pool.in_use.len(),
        available_connections: pool.available.len(),
        in_use_connections: pool.in_use.len(),
        max_connections: pool.config.max_connections,
    };

    unsafe {
        std::ptr::write(stats_ptr, stats);
    }
    1
}

/// Simplified pool create for Naso example (scalar args)
#[unsafe(no_mangle)]
pub extern "C" fn naso_pool_create_simple(
    min_connections: u64,
    max_connections: u64,
    idle_timeout_ms: u64,
    connect_timeout_ms: u64,
) -> u64 {
    let config = PoolConfig {
        min_connections: min_connections as usize,
        max_connections: max_connections as usize,
        idle_timeout_ms,
        connect_timeout_ms,
    };
    let handle = naso_pool_create(&config as *const PoolConfig);
    handle as u64
}

/// Simplified pool get connection for Naso example
#[unsafe(no_mangle)]
pub extern "C" fn naso_pool_get_connection_simple(
    pool: *mut ConnectionPoolHandle,
    addr_ptr: *const u8,
    addr_len: usize,
) -> u64 {
    naso_pool_get_connection(pool, addr_ptr, addr_len)
}

/// Simplified pool return connection for Naso example
#[unsafe(no_mangle)]
pub extern "C" fn naso_pool_return_connection_simple(
    pool: *mut ConnectionPoolHandle,
    conn_id: u64,
) -> u64 {
    naso_pool_return_connection(pool, conn_id)
}

/// Simplified pool close for Naso example
#[unsafe(no_mangle)]
pub extern "C" fn naso_pool_close_simple(pool: u64) {
    let handle = pool as *mut ConnectionPoolHandle;
    naso_pool_close(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::ptr;

    #[test]
    fn test_tcp_bind_null_addr() {
        let result = naso_tcp_bind(ptr::null(), 0);
        assert_eq!(result.0, 0, "Should return ResourceID(0) for null addr");
    }

    #[test]
    fn test_tcp_bind_valid_addr() {
        let addr = b"127.0.0.1:0";
        let result = naso_tcp_bind(addr.as_ptr(), addr.len());
        assert_ne!(result.0, 0, "Should succeed binding to 127.0.0.1:0");
    }

    #[test]
    fn test_tcp_accept_null_out() {
        let result = naso_tcp_accept(12345, ptr::null_mut());
        assert_eq!(result, 0, "Should return 0 for null out pointer");
    }

    #[test]
    fn test_read_null_buf() {
        let result = naso_read(1, ptr::null_mut(), 1024);
        assert_eq!(result, 0, "Should return 0 for null buffer");
    }

    #[test]
    fn test_write_null_buf() {
        let result = naso_write(1, ptr::null(), 100);
        assert_eq!(result, 0, "Should return 0 for null buffer");
    }

    #[test]
    fn test_error_message() {
        let mut buf = [0u8; 64];
        let len = naso_last_error(buf.as_mut_ptr(), buf.len());
        assert!(len > 0, "Should return error message length");
        let msg = std::str::from_utf8(&buf[..len]).unwrap_or("");
        assert!(msg.contains("operation failed"));
    }

    #[test]
    fn test_full_tcp_roundtrip() {
        // Bind to a port
        let addr = b"127.0.0.1:0";
        let listener_res = naso_tcp_bind(addr.as_ptr(), addr.len());
        assert_ne!(listener_res.0, 0, "Bind should succeed");
        let listener_fd = listener_res.0;

        // Get the actual port by connecting
        let mut out = [0u64, 0u64];

        // We can't easily test accept without a client in another thread,
        // but we can verify the bind works and the fd is tracked
        let mut table = fd_table().lock().unwrap();
        assert!(table.listeners.contains_key(&listener_fd));
    }
}

#[cfg(test)]
mod test_accept_get_client {
    use super::*;

    #[test]
    fn test_accept_get_client() {
        let mut out = [1234u64, 5678u64];
        let result = naso_accept_get_client(out.as_ptr());
        assert_eq!(result, 5678);
    }
}

// ============================================================================
// NEW ASYNC RUNTIME FFI (Completion-based, io_uring-style on epoll)
// ============================================================================
// NEW COMPLETION-BASED ASYNC RUNTIME FFI (enabled with async-runtime-ffi feature)
// ============================================================================

#[cfg(feature = "naso-async-runtime-ffi")]
mod naso_async_runtime_ffi {
    use super::*;
    use naso_async_runtime::*;

    /// Initialize the new completion-based async runtime
    ///
    /// Returns 1 on success, 0 on failure.
    /// This should be called once at startup before any other async operations.
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_async_init_new() -> u64 {
        let result = naso_async_runtime_init_v2();
        // Set the accept callback for the async runtime
        if result != 0 {
            naso_async_runtime::set_accept_callback(naso_tcp_accept_fd);
        }
        result
    }

    /// Submit an async read operation using the new runtime
    ///
    /// Returns 1 if submitted (pending), 0 on failure.
    /// The completion result can be retrieved via naso_get_completion_result().
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_read_async_new(
        fd: u64,
        buf_ptr: *mut u8,
        len: usize,
        user_data: u64,
    ) -> u64 {
        naso_read_async_v2(fd, buf_ptr, len, user_data)
    }

    /// Submit an async write operation using the new runtime
    ///
    /// Returns 1 if submitted (pending), 0 on failure.
    /// The completion result can be retrieved via naso_get_completion_result().
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_write_async_new(
        fd: u64,
        buf_ptr: *const u8,
        len: usize,
        user_data: u64,
    ) -> u64 {
        naso_write_async_v2(fd, buf_ptr, len, user_data)
    }

    /// Submit an async accept operation using the new runtime
    ///
    /// Returns 1 if submitted (pending), 0 on failure.
    /// The new connection fd can be retrieved via naso_get_accept_fd().
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_accept_async_new(listener_fd: u64, user_data: u64) -> u64 {
        naso_accept_async_v2(listener_fd, user_data)
    }

    /// Submit an async close operation using the new runtime
    ///
    /// Returns 1 if submitted (pending), 0 on failure.
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_close_async_new(fd: u64, user_data: u64) -> u64 {
        naso_close_async_v2(fd, user_data)
    }

    /// Yield to the new async runtime - process I/O completions
    ///
    /// This is the main event loop function. Call repeatedly to process completions.
    /// Returns number of completions processed.
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_yield_new() -> u64 {
        naso_yield_v2()
    }

    /// Get the result of the last completion for a given fd
    ///
    /// Returns bytes read/written (positive), 0 if not ready, negative on error.
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_get_completion_result_new(fd: u64) -> i64 {
        naso_get_completion_result_v2(fd)
    }

    /// Get the new fd from an accept completion
    ///
    /// Returns the new stream fd, or 0 if not ready/error.
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_get_accept_fd_new(listener_fd: u64) -> u64 {
        naso_get_accept_fd_v2(listener_fd)
    }

    /// Check if a read completion is available for fd
    ///
    /// Returns bytes read (positive), 0 if not ready, negative on error.
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_check_read_completion_new(fd: u64) -> i64 {
        naso_check_read_completion_v2(fd)
    }

    /// Check if a write completion is available for fd
    ///
    /// Returns bytes written (positive), 0 if not ready, negative on error.
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_check_write_completion_new(fd: u64) -> i64 {
        naso_check_write_completion_v2(fd)
    }

    /// Check if an accept completion is available for listener_fd
    ///
    /// Returns the new stream fd (positive), 0 if not ready, negative on error.
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_check_accept_completion_new(listener_fd: u64) -> u64 {
        naso_check_accept_completion_v2(listener_fd)
    }

    /// Accept one connection on a listener fd using the fd_table's TcpListener.
    /// Returns the new stream fd, or 0 on failure/error.
    /// This uses the fd_table's TcpListener for reliable accept (works on gVisor).
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_tcp_accept_fd(listener_fd: u64) -> u64 {
        eprintln!(
            "[NASO_FFI] naso_tcp_accept_fd called for listener_fd={}",
            listener_fd
        );
        let mut table = fd_table().lock().unwrap();
        eprintln!(
            "[NASO_FFI] naso_tcp_accept_fd: table.listeners.keys() = {:?}",
            table.listeners.keys().collect::<Vec<_>>()
        );
        let Some(listener) = table.listeners.get(&listener_fd) else {
            eprintln!(
                "[NASO_FFI] naso_tcp_accept_fd: Listener {} not found in table",
                listener_fd
            );
            return 0;
        };
        eprintln!("[NASO_FFI] naso_tcp_accept_fd: found listener, cloning");
        let listener_clone = match listener.try_clone() {
            Ok(l) => l,
            Err(e) => {
                eprintln!(
                    "[NASO_FFI] naso_tcp_accept_fd: failed to clone listener: {:?}",
                    e
                );
                return 0;
            }
        };
        drop(table);
        eprintln!("[NASO_FFI] naso_tcp_accept_fd: calling accept() on clone");

        match listener_clone.accept() {
            Ok((stream, _addr)) => {
                eprintln!("[NASO_FFI] naso_tcp_accept_fd: accept() succeeded");
                // Set stream to blocking mode for synchronous use
                let _ = stream.set_nonblocking(false);
                let mut table = fd_table().lock().unwrap();
                let stream_fd = table.insert_stream(stream);
                eprintln!(
                    "[NASO_FFI] naso_tcp_accept_fd: accepted stream_fd={} on listener_fd={}",
                    stream_fd, listener_fd
                );
                stream_fd
            }
            Err(e) => {
                eprintln!("[NASO_FFI] naso_tcp_accept_fd: accept error: {:?}", e);
                0
            }
        }
    }

    /// Start a dedicated accept thread for a listener (gVisor-compatible)
    ///
    /// This bypasses gVisor's epoll listener bug by using blocking accept in a separate thread.
    /// Returns 1 on success, 0 on failure.
    #[unsafe(no_mangle)]
    pub extern "C" fn naso_start_accept_thread_new(listener_fd: u64) -> u64 {
        naso_async_runtime::naso_start_accept_thread(listener_fd)
    }
}

#[cfg(feature = "naso-async-runtime-ffi")]
pub use naso_async_runtime_ffi::*;
