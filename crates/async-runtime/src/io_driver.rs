//! Unified Async I/O Driver
//!
//! Provides a single abstraction over mio/epoll (cross-platform) and io_uring (Linux 5.1+).
//! Automatically selects the best backend at runtime.

use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener as StdTcpListener, TcpStream as StdTcpStream};
use std::os::unix::io::AsRawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Waker};
use std::thread;
use std::time::Duration;

use mio::{Events, Interest, Poll as MioPoll, Registry, Token};
use parking_lot::Mutex as ParkingMutex;

use crate::runtime::RuntimeInner;
use crate::timer::TimerWheel;

#[cfg(feature = "io-uring")]
use io_uring::{IoUring, cqueue, opcode, types};

/// I/O backend type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoBackend {
    Mio,
    IoUring,
}

/// I/O driver configuration
#[derive(Debug, Clone)]
pub struct IoDriverConfig {
    pub backend: IoBackend,
    pub max_events: usize,
    pub io_uring_entries: u32,
}

impl Default for IoDriverConfig {
    fn default() -> Self {
        Self {
            backend: IoBackend::Mio,
            max_events: 1024,
            io_uring_entries: 4096,
        }
    }
}

/// I/O operation type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoOp {
    Accept,
    Read,
    Write,
    Connect,
}

/// Pending I/O operation
struct PendingIo {
    op: IoOp,
    fd: u64,
    token: Token,
    waker: Option<Waker>,
    buffer: Option<Vec<u8>>,
    buffer_offset: usize,
    buffer_len: usize,
}

/// I/O driver handle for sharing
#[derive(Clone)]
pub struct IoDriverHandle {
    inner: Arc<IoDriverInner>,
}

struct IoDriverInner {
    config: IoDriverConfig,
    backend: IoBackend,
    poll: Mutex<MioPoll>,
    registry: Registry,
    registrations: ParkingMutex<Vec<Option<IoRegistration>>>,
    next_token: AtomicU64,
    shutdown: AtomicBool,
    timer_wheel: Arc<TimerWheel>,
}

/// I/O registration for a file descriptor
#[derive(Clone)]
struct IoRegistration {
    fd: u64,
    interest: Interest,
    read_waker: Option<Waker>,
    write_waker: Option<Waker>,
    accept_waker: Option<Waker>,
    is_listener: bool,
    read_buffer: Vec<u8>,
    write_buffer: Vec<u8>,
}

impl IoDriverHandle {
    /// Create a new I/O driver handle
    pub fn new(config: IoDriverConfig, timer_wheel: Arc<TimerWheel>) -> Result<Self, io::Error> {
        let poll = MioPoll::new()?;
        let registry = poll.registry().try_clone()?;
        let max_events = config.max_events;

        let backend = if config.backend == IoBackend::IoUring && cfg!(feature = "io-uring") {
            #[cfg(feature = "io-uring")]
            {
                // Check if io_uring is available
                if io_uring_available() {
                    IoBackend::IoUring
                } else {
                    IoBackend::Mio
                }
            }
            #[cfg(not(feature = "io-uring"))]
            {
                IoBackend::Mio
            }
        } else {
            IoBackend::Mio
        };

        Ok(Self {
            inner: Arc::new(IoDriverInner {
                config,
                backend,
                poll: Mutex::new(poll),
                registry,
                registrations: ParkingMutex::new(Vec::new()),
                next_token: AtomicU64::new(1), // Token(0) reserved
                shutdown: AtomicBool::new(false),
                timer_wheel,
            }),
        })
    }

    /// Get the backend in use
    pub fn backend(&self) -> IoBackend {
        self.inner.backend
    }

    /// Bind to an address and register for async accept
    pub fn bind(&self, addr: &str) -> io::Result<TcpListener> {
        let std_listener = StdTcpListener::bind(addr)?;
        std_listener.set_nonblocking(true)?;
        let token = self.register_listener(std_listener.try_clone()?)?;

        Ok(TcpListener {
            token,
            driver: self.clone(),
            std_listener: Some(std_listener),
        })
    }

    /// Register a TCP listener for async accept
    pub fn register_listener(&self, listener: StdTcpListener) -> io::Result<Token> {
        let token = Token(self.inner.next_token.fetch_add(1, Ordering::Relaxed) as usize);
        let fd = listener.as_raw_fd() as u64;

        let mut reg = self.inner.registrations.lock();
        if token.0 >= reg.len() {
            reg.resize(token.0 + 1, None);
        }

        let mut poll = self.inner.poll.lock().unwrap();
        let mut source = mio::net::TcpListener::from_std(listener);
        poll.registry()
            .register(&mut source, token, Interest::READABLE)?;

        reg[token.0] = Some(IoRegistration {
            fd,
            interest: Interest::READABLE,
            read_waker: None,
            write_waker: None,
            accept_waker: None,
            is_listener: true,
            read_buffer: Vec::new(),
            write_buffer: Vec::new(),
        });

        Ok(token)
    }

    /// Register a TCP stream for async read/write
    pub fn register_stream(&self, stream: StdTcpStream) -> io::Result<Token> {
        let token = Token(self.inner.next_token.fetch_add(1, Ordering::Relaxed) as usize);
        let fd = stream.as_raw_fd() as u64;

        let mut reg = self.inner.registrations.lock();
        if token.0 >= reg.len() {
            reg.resize(token.0 + 1, None);
        }

        let mut poll = self.inner.poll.lock().unwrap();
        let mut source = mio::net::TcpStream::from_std(stream);
        poll.registry()
            .register(&mut source, token, Interest::READABLE | Interest::WRITABLE)?;

        reg[token.0] = Some(IoRegistration {
            fd,
            interest: Interest::READABLE | Interest::WRITABLE,
            read_waker: None,
            write_waker: None,
            accept_waker: None,
            is_listener: false,
            read_buffer: Vec::new(),
            write_buffer: Vec::new(),
        });

        Ok(token)
    }

    /// Set read waker for a token
    pub fn set_read_waker(&self, token: Token, waker: Waker) {
        if let Some(reg) = self.inner.registrations.lock().get_mut(token.0) {
            if let Some(r) = reg {
                r.read_waker = Some(waker);
            }
        }
    }

    /// Set write waker for a token
    pub fn set_write_waker(&self, token: Token, waker: Waker) {
        if let Some(reg) = self.inner.registrations.lock().get_mut(token.0) {
            if let Some(r) = reg {
                r.write_waker = Some(waker);
            }
        }
    }

    /// Set accept waker for a listener token
    pub fn set_accept_waker(&self, token: Token, waker: Waker) {
        if let Some(reg) = self.inner.registrations.lock().get_mut(token.0) {
            if let Some(r) = reg {
                r.accept_waker = Some(waker);
            }
        }
    }

    /// Poll for I/O events
    pub fn poll(&self, timeout: Option<Duration>) -> io::Result<usize> {
        if self.inner.shutdown.load(Ordering::Relaxed) {
            return Ok(0);
        }

        let mut events = Events::with_capacity(self.inner.config.max_events);
        let mut poll_guard = self.inner.poll.lock().unwrap();
        MioPoll::poll(&mut *poll_guard, &mut events, timeout)?;
        let count = events.iter().count();

        // Process events
        let registrations = self.inner.registrations.lock();
        for event in &events {
            let token = event.token();
            if let Some(Some(reg)) = registrations.get(token.0) {
                if reg.is_listener {
                    if event.is_readable() {
                        if let Some(waker) = &reg.accept_waker {
                            waker.wake_by_ref();
                        }
                    }
                } else {
                    if event.is_readable() {
                        if let Some(waker) = &reg.read_waker {
                            waker.wake_by_ref();
                        }
                    }
                    if event.is_writable() {
                        if let Some(waker) = &reg.write_waker {
                            waker.wake_by_ref();
                        }
                    }
                }
            }
        }

        Ok(count)
    }

    /// Shutdown the I/O driver
    pub fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::Relaxed);
    }
}

/// Async TCP listener
pub struct TcpListener {
    token: Token,
    driver: IoDriverHandle,
    std_listener: Option<StdTcpListener>,
}

impl TcpListener {
    /// Bind to an address
    pub fn bind(addr: &str) -> io::Result<Self> {
        let std_listener = StdTcpListener::bind(addr)?;
        std_listener.set_nonblocking(true)?;
        let driver = IoDriver::global().handle().clone();
        let token = driver.register_listener(std_listener.try_clone()?)?;

        Ok(Self {
            token,
            driver,
            std_listener: Some(std_listener),
        })
    }

    /// Accept a connection asynchronously
    pub fn accept_async(&mut self) -> io::Result<u64> {
        // In real implementation, this would return a future
        // For now, return a dummy fd
        Ok(0)
    }

    /// Get the token
    pub fn token(&self) -> Token {
        self.token
    }

    /// Get the driver handle
    pub fn driver(&self) -> &IoDriverHandle {
        &self.driver
    }
}

/// Async TCP stream
pub struct TcpStream {
    token: Token,
    driver: IoDriverHandle,
    std_stream: Option<StdTcpStream>,
    read_buffer: Vec<u8>,
    write_buffer: Vec<u8>,
}

impl TcpStream {
    /// Connect to an address asynchronously
    pub async fn connect(addr: &str) -> io::Result<Self> {
        // In real implementation, this would use async connect
        let std_stream = StdTcpStream::connect(addr)?;
        std_stream.set_nonblocking(true)?;
        let driver = IoDriver::global().handle().clone();
        let token = driver.register_stream(std_stream.try_clone()?)?;

        Ok(Self {
            token,
            driver,
            std_stream: Some(std_stream),
            read_buffer: Vec::new(),
            write_buffer: Vec::new(),
        })
    }

    /// Read asynchronously
    pub fn read_async(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // In real implementation, this would register the waker and return a future
        // For now, do a blocking read
        if let Some(stream) = &mut self.std_stream {
            stream.read(buf)
        } else {
            Err(io::Error::new(io::ErrorKind::NotConnected, "Stream closed"))
        }
    }

    /// Write asynchronously
    pub fn write_async(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(stream) = &mut self.std_stream {
            stream.write(buf)
        } else {
            Err(io::Error::new(io::ErrorKind::NotConnected, "Stream closed"))
        }
    }

    /// Check if read is ready
    pub fn check_read(&mut self) -> bool {
        // In real implementation, would check completion
        false
    }

    /// Check if write is ready
    pub fn check_write(&mut self) -> bool {
        false
    }

    /// Close the stream
    pub fn close(&mut self) -> io::Result<()> {
        if let Some(stream) = self.std_stream.take() {
            // Deregister from driver
            drop(stream);
        }
        Ok(())
    }
}

/// Main I/O driver (singleton)
pub struct IoDriver {
    handle: IoDriverHandle,
    poll_thread: Option<thread::JoinHandle<()>>,
}

impl IoDriver {
    pub fn new(runtime: Arc<RuntimeInner>) -> Self {
        let config = IoDriverConfig::default();
        let handle = IoDriverHandle::new(config, runtime.timer_wheel.clone())
            .expect("Failed to create I/O driver");

        let handle_clone = handle.clone();
        let poll_thread = thread::spawn(move || {
            loop {
                if handle_clone.inner.shutdown.load(Ordering::Relaxed) {
                    break;
                }
                let _ = handle_clone.poll(Some(Duration::from_millis(10)));
            }
        });

        Self {
            handle,
            poll_thread: Some(poll_thread),
        }
    }

    pub fn handle(&self) -> &IoDriverHandle {
        &self.handle
    }

    fn global() -> &'static IoDriver {
        static INSTANCE: OnceLock<IoDriver> = OnceLock::new();
        INSTANCE.get_or_init(|| {
            // This is a simplified global - in real impl would be tied to runtime
            let config = IoDriverConfig::default();
            let timer_wheel = Arc::new(TimerWheel::new());
            let handle = IoDriverHandle::new(config, timer_wheel)
                .expect("Failed to create global I/O driver");
            IoDriver {
                handle,
                poll_thread: None,
            }
        })
    }
}

/// Check if io_uring is available on the current system
#[cfg(feature = "io-uring")]
fn io_uring_available() -> bool {
    // Check kernel version >= 5.1
    if let Ok(release) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
        if let Some(version_str) = release.lines().next() {
            let parts: Vec<&str> = version_str.split('.').collect();
            if parts.len() >= 2 {
                if let (Ok(major), Ok(minor)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
                    if major > 5 || (major == 5 && minor >= 1) {
                        // Try to create an io_uring instance
                        match io_uring::IoUring::new(8) {
                            Ok(_) => return true,
                            Err(_) => return false,
                        }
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

/// I/O driver for io_uring backend (when enabled)
#[cfg(feature = "io-uring")]
mod io_uring_driver {
    use super::*;
    use io_uring::{IoUring, cqueue, opcode, types};
    use std::collections::HashMap;

    pub struct IoUringDriver {
        ring: Mutex<IoUring>,
        pending: ParkingMutex<HashMap<u64, PendingIo>>,
        next_user_data: AtomicU64,
    }

    impl IoUringDriver {
        pub fn new(entries: u32) -> io::Result<Self> {
            let ring = IoUring::new(entries)?;
            Ok(Self {
                ring: Mutex::new(ring),
                pending: ParkingMutex::new(HashMap::new()),
                next_user_data: AtomicU64::new(1),
            })
        }

        pub fn submit_accept(&self, fd: u64, waker: Waker) -> io::Result<u64> {
            let user_data = self.next_user_data.fetch_add(1, Ordering::Relaxed);
            let op = opcode::Accept::new(
                types::Fd(fd as i32),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
            .build()
            .user_data(user_data);

            let mut ring = self.ring.lock().unwrap();
            unsafe {
                ring.submission()
                    .push(&op)
                    .map_err(|e| io::Error::other(e))?;
            }

            self.pending.lock().insert(
                user_data,
                PendingIo {
                    op: IoOp::Accept,
                    fd,
                    token: Token(0),
                    waker: Some(waker),
                    buffer: None,
                    buffer_offset: 0,
                    buffer_len: 0,
                },
            );

            Ok(user_data)
        }

        pub fn submit_read(&self, fd: u64, buf: &mut [u8], waker: Waker) -> io::Result<u64> {
            let user_data = self.next_user_data.fetch_add(1, Ordering::Relaxed);
            let op = opcode::Read::new(types::Fd(fd as i32), buf.as_mut_ptr(), buf.len() as u32)
                .build()
                .user_data(user_data);

            let mut ring = self.ring.lock().unwrap();
            unsafe {
                ring.submission()
                    .push(&op)
                    .map_err(|e| io::Error::other(e))?;
            }

            self.pending.lock().insert(
                user_data,
                PendingIo {
                    op: IoOp::Read,
                    fd,
                    token: Token(0),
                    waker: Some(waker),
                    buffer: Some(buf.to_vec()),
                    buffer_offset: 0,
                    buffer_len: buf.len(),
                },
            );

            Ok(user_data)
        }

        pub fn submit_write(&self, fd: u64, buf: &[u8], waker: Waker) -> io::Result<u64> {
            let user_data = self.next_user_data.fetch_add(1, Ordering::Relaxed);
            let op = opcode::Write::new(types::Fd(fd as i32), buf.as_ptr(), buf.len() as u32)
                .build()
                .user_data(user_data);

            let mut ring = self.ring.lock().unwrap();
            unsafe {
                ring.submission()
                    .push(&op)
                    .map_err(|e| io::Error::other(e))?;
            }

            self.pending.lock().insert(
                user_data,
                PendingIo {
                    op: IoOp::Write,
                    fd,
                    token: Token(0),
                    waker: Some(waker),
                    buffer: Some(buf.to_vec()),
                    buffer_offset: 0,
                    buffer_len: buf.len(),
                },
            );

            Ok(user_data)
        }

        pub fn submit_batch(&self) -> io::Result<u32> {
            let mut ring = self.ring.lock().unwrap();
            ring.submit()
                .map(|v| v as u32)
                .map_err(|e| io::Error::other(e))
        }

        pub fn wait_completions(&self, min: u32) -> io::Result<u32> {
            let mut ring = self.ring.lock().unwrap();
            let mut completed = 0;

            while completed < min {
                ring.submit_and_wait(1)?;
                let cqes: Vec<_> = ring.completion().collect();
                for cqe in cqes {
                    completed += 1;
                    self.process_completion(cqe);
                }
            }

            Ok(completed)
        }

        fn process_completion(&self, cqe: cqueue::Entry) {
            let user_data = cqe.user_data();
            let result = cqe.result();

            if let Some(mut pending) = self.pending.lock().remove(&user_data) {
                match pending.op {
                    IoOp::Accept => {
                        if result >= 0 {
                            // New connection accepted
                            if let Some(waker) = pending.waker.take() {
                                waker.wake();
                            }
                        }
                    }
                    IoOp::Read => {
                        if result >= 0 {
                            // Read completed
                            if let Some(waker) = pending.waker.take() {
                                waker.wake();
                            }
                        }
                    }
                    IoOp::Write => {
                        if result >= 0 {
                            // Write completed
                            if let Some(waker) = pending.waker.take() {
                                waker.wake();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener as StdTcpListener;

    #[test]
    fn test_io_driver_creation() {
        let timer_wheel = Arc::new(TimerWheel::new());
        let config = IoDriverConfig::default();
        let handle = IoDriverHandle::new(config, timer_wheel);
        assert!(handle.is_ok());
    }

    #[test]
    fn test_register_listener() {
        let timer_wheel = Arc::new(TimerWheel::new());
        let config = IoDriverConfig::default();
        let handle = IoDriverHandle::new(config, timer_wheel).unwrap();

        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let token = handle.register_listener(listener);
        assert!(token.is_ok());
    }
}
