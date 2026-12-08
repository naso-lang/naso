//! Naso Async Runtime - Completion-Based Async I/O (io_uring-style on epoll)
//!
//! Features:
//! - Single dedicated epoll thread (runs epoll_wait in a loop, zero Naso involvement)
//! - Lock-free ring buffers (SPSC) for submissions and completions
//! - Buffer registry (register once, reuse by index)
//! - Listener handling inside epoll thread (non-blocking accept, posts completion)
//! - No mutex in naso_yield hot path (just atomic ring buffer reads)

#![allow(clippy::too_many_arguments)]

pub mod ring_buffer;
pub mod epoll_thread;
pub mod buffer_registry;
pub mod runtime;
pub mod ffi;
pub mod completion_queue;

// Re-export FFI functions for external crates
pub use crate::ffi::*;
pub use crate::completion_queue::CompletionQueue;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ring_buffer_basic() {
        let ring = ring_buffer::RingBuffer::<u64>::new(16);
        assert!(ring.push(42));
        assert_eq!(ring.pop(), Some(42));
        assert_eq!(ring.pop(), None);
    }

    #[test]
    fn test_ring_buffer_wrap() {
        use crate::ring_buffer::RingBuffer;
        let ring = RingBuffer::<u64>::new(4); // capacity 4, usable 3
        for i in 0..3 {
            assert!(ring.push(i));
        }
        assert!(!ring.push(3)); // full
        for i in 0..3 {
            assert_eq!(ring.pop(), Some(i));
        }
        assert_eq!(ring.pop(), None);
    }
}