#![warn(missing_docs)]

//! Naso GC — Compacting Generational Garbage Collector
//!
//! This crate provides an opt-in, compacting generational garbage collector
//! for long-running Naso services. It is designed to complement the arena
//! and slab allocators by handling long-lived objects that don't fit the
//! request-scoped or fixed-size patterns.
//!
//! # Features
//!
//! - **Generational Collection**: Young generation (nursery) collected frequently,
//!   old generation collected incrementally
//! - **Compacting**: Eliminates fragmentation by moving objects
//! - **Write Barriers**: Incremental/concurrent collection support
//! - **Opt-in**: Only manages objects explicitly allocated via GC API
//! - **Finalization**: Support for finalizers on collected objects
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────┐
//! │                      Naso GC                                │
//! │  ┌─────────────────┐  ┌─────────────────────────────────┐  │
//! │  │   Nursery       │  │   Old Generation                │  │
//! │  │   (Eden +       │  │   (Incremental, Compacting)     │  │
//! │  │    Survivors)   │  │                                 │  │
//! │  │                 │  │  ┌─────────┐ ┌─────────┐        │  │
//! │  │  ┌─────┐┌─────┐ │  │  │ Page 1  │ │ Page 2  │  ...   │  │
//! │  │  │ Eden││From │ │  │  │ (compact)│ │(compact)│        │  │
//! │  │  │     ││To   │ │  │  └─────────┘ └─────────┘        │  │
//! │  │  └─────┘└─────┘ │  │                                 │  │
//! │  └────────┬────────┘  └──────────────┬──────────────────┘  │
//! │           │                            │                   │
//! │           ▼                            ▼                   │
//! │  ┌─────────────────────────────────────────────────────┐   │
//! │  │            Write Barrier / Remembered Set           │   │
//! │  └─────────────────────────────────────────────────────┘   │
//! └─────────────────────────────────────────────────────────────┘
//! ```
//!
//! # Example
//!
//! ```rust,no_run
//! use naso_gc::{GcRuntime, GcConfig};
//!
//! fn main() {
//!     let runtime = GcRuntime::new(GcConfig::default()).expect("Failed to create GC runtime");
//!
//!     // GC runtime created successfully
//!     println!("GC runtime initialized");
//!
//!     // Trigger collection (or let runtime do it automatically)
//!     runtime.collect().expect("Collection failed");
//! }
//! ```

pub mod gc;
pub mod runtime;
pub mod object;
pub mod collector;
pub mod write_barrier;
pub mod finalizer;
pub mod stats;

pub use gc::{Gc, GcWeak};
pub use runtime::{GcRuntime, GcConfig, GcHandle};
pub use object::{GcObject, GcHeader, ObjectId, Generation};
pub use collector::{Collector, CollectionStats};
pub use write_barrier::{WriteBarrier, RememberedSet};
pub use finalizer::{Finalizer, FinalizerQueue};
pub use stats::{GcStats, GenerationStats};

/// Error types for GC operations
#[derive(Debug, thiserror::Error)]
pub enum GcError {
    #[error("Out of memory: {0}")]
    OutOfMemory(String),

    #[error("Object not found: {0}")]
    ObjectNotFound(String),

    #[error("Invalid object state: {0}")]
    InvalidState(String),

    #[error("Collection in progress")]
    CollectionInProgress,

    #[error("Finalizer error: {0}")]
    FinalizerError(String),

    #[error("Configuration error: {0}")]
    ConfigError(String),
}

/// Result type for GC operations
pub type Result<T> = std::result::Result<T, GcError>;

/// Naso GC version
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version() {
        assert!(!VERSION.is_empty());
    }
}
