#![warn(missing_docs)]

//! Naso Arena — Specialized Memory Allocators for Naso
//!
//! This crate provides high-performance memory allocators designed for Naso's
//! workload patterns: per-thread arenas for request-scoped allocations, slab
//! allocators for fixed-size objects (async state machines), and huge page
//! allocators for TLB optimization.
//!
//! # Features
//!
//! - **Per-thread Arena Allocator** (`arena`): Zero-contention bump-pointer allocation
//!   for request lifetimes. Each thread owns its arena; no locking required.
//! - **Slab Allocator** (`slab`): Fixed-size object pools for async state machines,
//!   eliminating fragmentation for uniformly-sized allocations.
//! - **Huge Page Allocator** (`huge-pages`): 2MB/1GB page support for hot data
//!   structures, reducing TLB misses.
//! - **Allocator API** (`allocator-api`): Implements `allocator-api2` traits for
//!   integration with standard containers.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────┐
//! │                    Naso Application                         │
//! │  ┌─────────────┐  ┌─────────────┐  ┌─────────────────────┐ │
//! │  │ Thread 1    │  │ Thread 2    │  │ Thread N            │ │
//! │  │ ┌─────────┐ │  │ ┌─────────┐ │  │ ┌─────────────────┐ │ │
//! │  │ │ Arena   │ │  │ │ Arena   │ │  │ │ Arena           │ │ │
//! │  │ │ (bump)  │ │  │ │ (bump)  │ │  │ │ (bump)          │ │ │
//! │  │ └─────────┘ │  │ └─────────┘ │  │ └─────────────────┘ │ │
//! │  │ ┌─────────┐ │  │ ┌─────────┐ │  │ ┌─────────────────┐ │ │
//! │  │ │ Slab    │ │  │ │ Slab    │ │  │ │ Slab            │ │ │
//! │  │ │ (futures)│ │  │ │ (futures)│ │  │ │ (futures)       │ │ │
//! │  │ └─────────┘ │  │ └─────────┘ │  │ └─────────────────┘ │ │
//! │  └─────────────┘  └─────────────┘  └─────────────────────┘ │
//! │         │               │                     │             │
//! │         └───────────────┼─────────────────────┘             │
//! │                         ▼                                   │
//! │              ┌─────────────────────┐                        │
//! │              │   Huge Page Pool    │   (2MB/1GB pages)      │
//! │              │   (shared, NUMA)    │                        │
//! │              └─────────────────────┘                        │
//! └─────────────────────────────────────────────────────────────┘
//! ```
//!
//! # Example
//!
//! ```rust,no_run
//! use naso_arena::{Arena, SlabAllocator, HugePageAllocator, HugePageConfig, HugePageSize};
//!
//! fn main() {
//!     // Per-thread arena for request-scoped allocations
//!     let arena = Arena::new(1024 * 1024); // 1MB initial
//!     let data = arena.alloc_slice(1024);  // Allocate 1KB slice
//!
//!     // Slab allocator for fixed-size objects (e.g., async futures)
//!     let slab = SlabAllocator::new(256, 1000); // 256-byte objects, 1000 capacity
//!     let obj = slab.allocate().expect("slab exhausted");
//!
//!     // Huge page allocator for hot data
//!     let config = HugePageConfig {
//!         page_size: HugePageSize::Size2MB,
//!         ..Default::default()
//!     };
//!     let huge = HugePageAllocator::new(config).expect("huge pages unavailable");
//!     let hot_data = huge.allocate(64 * 1024).expect("huge page exhausted");
//! }
//! ```

#[cfg(feature = "arena")]
pub mod arena;
#[cfg(feature = "slab")]
pub mod slab;
#[cfg(feature = "huge-pages")]
pub mod huge_pages;

#[cfg(feature = "arena")]
pub use arena::{Arena, ArenaStats, ThreadLocalArena};

#[cfg(feature = "slab")]
pub use slab::{SlabAllocator, SlabStats, SlabConfig};

#[cfg(feature = "huge-pages")]
pub use huge_pages::{HugePageAllocator, HugePageConfig, HugePageStats, HugePageSize};

/// Error types for allocator operations
#[derive(Debug, thiserror::Error)]
pub enum AllocError {
    #[error("Out of memory: requested {requested} bytes, available {available}")]
    OutOfMemory { requested: usize, available: usize },

    #[error("Huge pages not available: {0}")]
    HugePagesUnavailable(String),

    #[error("Alignment requirement not met: requested {requested}, got {actual}")]
    AlignmentError { requested: usize, actual: usize },

    #[error("Slab exhausted: no free slots in slab of size {slab_size}")]
    SlabExhausted { slab_size: usize },

    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("System error: {0}")]
    SystemError(#[from] std::io::Error),
}

/// Result type for allocator operations
pub type Result<T> = std::result::Result<T, AllocError>;

/// Global allocator statistics
#[derive(Debug, Default, Clone, Copy)]
pub struct GlobalStats {
    pub arena_bytes_allocated: usize,
    pub arena_bytes_deallocated: usize,
    pub slab_bytes_allocated: usize,
    pub slab_bytes_deallocated: usize,
    pub huge_bytes_allocated: usize,
    pub huge_bytes_deallocated: usize,
}

impl GlobalStats {
    pub fn total_allocated(&self) -> usize {
        self.arena_bytes_allocated + self.slab_bytes_allocated + self.huge_bytes_allocated
    }

    pub fn total_deallocated(&self) -> usize {
        self.arena_bytes_deallocated + self.slab_bytes_deallocated + self.huge_bytes_deallocated
    }

    pub fn current_usage(&self) -> usize {
        self.total_allocated().saturating_sub(self.total_deallocated())
    }
}

/// Naso Arena version
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version() {
        assert!(!VERSION.is_empty());
    }

    #[test]
    fn test_global_stats() {
        let stats = GlobalStats::default();
        assert_eq!(stats.total_allocated(), 0);
        assert_eq!(stats.current_usage(), 0);
    }
}
