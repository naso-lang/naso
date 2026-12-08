//! Naso Async Runtime - Phase 32: Multi-Threaded Work-Stealing Async Runtime
//!
//! Features:
//! - Chase-Lev work-stealing deque per worker (zero-contention task stealing)
//! - Per-CPU run queues with sharded global queue (NUMA-aware, scales to 64+ cores)
//! - Unified async I/O driver (mio/epoll + io_uring)
//! - Hierarchical timer wheel (O(1) timer insertion, beats Tokio's heap)
//! - Dedicated blocking pool (spawn_blocking never stalls async tasks)
//! - Runtime metrics (per-task, per-worker stats, built-in observability)

#![allow(clippy::too_many_arguments)]

pub mod chase_lev;
pub mod io_driver;
#[cfg(feature = "io-uring")]
pub mod io_uring;
pub mod metrics;
pub mod runtime;
pub mod task;
pub mod timer;
pub mod blocking;
pub mod waker;

// Re-exports for Naso FFI integration
pub use crate::runtime::{Runtime, RuntimeConfig, RuntimeHandle, GLOBAL_RUNTIME};
pub use crate::task::{Task, TaskId, JoinHandle, NJoinHandle, spawn, spawn_blocking, NFuture, FutureWrap, NSender, NReceiver, nchannel};
pub use crate::timer::{sleep, sleep_ms, TimerWheel};
pub use crate::io_driver::{IoDriver, IoDriverHandle, TcpListener, TcpStream};
pub use crate::blocking::BlockingPool;
pub use crate::metrics::{RuntimeMetrics, WorkerMetrics, WorkerMetricsSnapshot, TaskMetrics};
pub use crate::waker::{yield_now};

// FFI-compatible types
use std::ffi::c_void;
use std::sync::atomic::Ordering;

// Remove FFI exports - naso-ffi is the FFI layer

// Need to import Pin for FFI
use std::future::Future;
use std::pin::Pin;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runtime_basic() {
        let config = RuntimeConfig::new().with_workers(2);
        let runtime = Runtime::new(config).expect("Failed to create runtime");
        let handle = RuntimeHandle::new(runtime);
        // Test basic functionality
        assert!(handle.inner.is_null() == false);
    }
}