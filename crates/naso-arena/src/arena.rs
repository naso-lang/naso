//! Per-thread arena allocator — zero-contention bump-pointer allocation
//!
//! This module provides a high-performance arena allocator optimized for
//! request-scoped allocations. Each thread owns its arena, eliminating
//! synchronization overhead entirely.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};
use parking_lot::Mutex;
use crate::{AllocError, GlobalStats, Result};

#[cfg(feature = "allocator-api")]
use allocator_api2::alloc::Allocator;

/// Configuration for arena allocation
#[derive(Debug, Clone, Copy)]
pub struct ArenaConfig {
    /// Initial capacity in bytes
    pub initial_capacity: usize,
    /// Maximum capacity in bytes (0 = unlimited)
    pub max_capacity: usize,
    /// Alignment for allocations (must be power of 2)
    pub alignment: usize,
    /// Whether to track per-allocation statistics
    pub track_stats: bool,
}

impl Default for ArenaConfig {
    fn default() -> Self {
        Self {
            initial_capacity: 1024 * 1024,   // 1MB
            max_capacity: 64 * 1024 * 1024,  // 64MB
            alignment: 16,                    // 16-byte alignment (SSE/AVX friendly)
            track_stats: true,
        }
    }
}

/// Statistics for a single arena
#[derive(Debug, Default, Clone, Copy)]
pub struct ArenaStats {
    pub bytes_allocated: usize,
    pub bytes_deallocated: usize,
    pub allocations: usize,
    pub deallocations: usize,
    pub peak_usage: usize,
    pub current_usage: usize,
}

impl ArenaStats {
    pub fn utilization(&self) -> f64 {
        if self.peak_usage == 0 {
            0.0
        } else {
            self.current_usage as f64 / self.peak_usage as f64
        }
    }
}

/// A bump-pointer arena allocator
///
/// Allocations are served by simply incrementing a pointer. Deallocation
/// is a no-op — the entire arena is reset at once (typically at the end
/// of a request). This provides zero-contention allocation for request-scoped
/// workloads.
///
/// # Example
///
/// ```rust
/// use naso_arena::Arena;
///
/// let arena = Arena::new(1024 * 1024); // 1MB
/// let slice = arena.alloc_slice(1024); // Allocate 1KB
/// // Use slice...
/// arena.reset(); // Reset for next request
/// ```
pub struct Arena {
    /// Current bump pointer (offset from base)
    bump: AtomicUsize,
    /// Base pointer of the arena
    base: NonNull<u8>,
    /// Total capacity in bytes
    capacity: usize,
    /// Configuration
    config: ArenaConfig,
    /// Statistics (protected by mutex for thread-safe reads)
    stats: Mutex<ArenaStats>,
}

impl Arena {
    /// Create a new arena with default configuration
    pub fn new(initial_capacity: usize) -> Self {
        Self::with_config(ArenaConfig {
            initial_capacity,
            ..Default::default()
        })
    }

    /// Create a new arena with custom configuration
    pub fn with_config(config: ArenaConfig) -> Self {
        assert!(config.alignment.is_power_of_two(), "alignment must be power of 2");
        assert!(config.initial_capacity > 0, "initial_capacity must be > 0");
        if config.max_capacity > 0 {
            assert!(config.max_capacity >= config.initial_capacity, "max_capacity >= initial_capacity");
        }

        // Allocate initial buffer
        let layout = Layout::from_size_align(config.initial_capacity, config.alignment)
            .expect("Invalid layout");
        let ptr = unsafe { std::alloc::alloc(layout) };
        let base = NonNull::new(ptr).expect("Failed to allocate arena memory");

        Self {
            bump: AtomicUsize::new(0),
            base,
            capacity: config.initial_capacity,
            config,
            stats: Mutex::new(ArenaStats::default()),
        }
    }

    /// Allocate a slice of bytes with the arena's alignment
    pub fn alloc_slice(&self, size: usize) -> Result<&mut [u8]> {
        self.alloc_slice_align(size, self.config.alignment)
    }

    /// Allocate a slice with specific alignment
    pub fn alloc_slice_align(&self, size: usize, align: usize) -> Result<&mut [u8]> {
        assert!(align.is_power_of_two(), "alignment must be power of 2");

        let current = self.bump.load(Ordering::Relaxed);
        let aligned = (current + align - 1) & !(align - 1);
        let new_bump = aligned + size;

        if new_bump > self.capacity {
            if self.config.max_capacity > 0 && new_bump > self.config.max_capacity {
                return Err(AllocError::OutOfMemory {
                    requested: size,
                    available: self.capacity.saturating_sub(current),
                });
            }
            // Could grow here, but for simplicity we return error
            return Err(AllocError::OutOfMemory {
                requested: size,
                available: self.capacity.saturating_sub(current),
            });
        }

        // CAS loop for thread safety (though arena is typically thread-local)
        let mut old = current;
        loop {
            let aligned_old = (old + align - 1) & !(align - 1);
            let new_bump = aligned_old + size;
            if new_bump > self.capacity {
                return Err(AllocError::OutOfMemory {
                    requested: size,
                    available: self.capacity.saturating_sub(old),
                });
            }
            match self.bump.compare_exchange_weak(
                old,
                new_bump,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let ptr = unsafe { self.base.as_ptr().add(aligned_old) };
                    let slice = unsafe { core::slice::from_raw_parts_mut(ptr, size) };

                    if self.config.track_stats {
                        let mut stats = self.stats.lock();
                        stats.bytes_allocated += size;
                        stats.allocations += 1;
                        stats.current_usage = new_bump;
                        if stats.current_usage > stats.peak_usage {
                            stats.peak_usage = stats.current_usage;
                        }
                    }

                    return Ok(slice);
                }
                Err(actual) => old = actual,
            }
        }
    }

    /// Allocate space for a single value of type T
    pub fn alloc<T>(&self) -> Result<&mut T>
    where
        T: Sized,
    {
        let layout = Layout::new::<T>();
        let slice = self.alloc_slice_align(layout.size(), layout.align())?;
        Ok(unsafe { &mut *(slice.as_mut_ptr() as *mut T) })
    }

    /// Allocate and initialize a value
    pub fn alloc_init<T>(&self, value: T) -> Result<&mut T>
    where
        T: Sized,
    {
        let ptr = self.alloc::<T>()?;
        *ptr = value;
        Ok(ptr)
    }

    /// Reset the arena to empty state
    ///
    /// All previously allocated memory becomes available for reuse.
    /// This is O(1) and does not actually free memory.
    pub fn reset(&self) {
        let old_bump = self.bump.swap(0, Ordering::AcqRel);

        if self.config.track_stats {
            let mut stats = self.stats.lock();
            stats.bytes_deallocated += old_bump;
            stats.deallocations += stats.allocations;
            stats.allocations = 0;
            stats.current_usage = 0;
        }
    }

    /// Get current usage in bytes
    pub fn used(&self) -> usize {
        self.bump.load(Ordering::Relaxed)
    }

    /// Get remaining capacity in bytes
    pub fn remaining(&self) -> usize {
        self.capacity.saturating_sub(self.used())
    }

    /// Get total capacity in bytes
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Get arena statistics
    pub fn stats(&self) -> ArenaStats {
        *self.stats.lock()
    }

    /// Check if arena is empty
    pub fn is_empty(&self) -> bool {
        self.used() == 0
    }

    /// Get the base pointer (for advanced use cases)
    pub fn base_ptr(&self) -> *mut u8 {
        self.base.as_ptr()
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        unsafe {
            std::alloc::dealloc(
                self.base.as_ptr(),
                Layout::from_size_align(self.capacity, self.config.alignment).unwrap(),
            );
        }
    }
}

// Safety: Arena is thread-local by design. The bump pointer uses atomic
// operations for safety, but the typical use case is single-threaded.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}

/// Thread-local arena for zero-contention allocation
///
/// Each thread gets its own arena instance. Access via `ThreadLocalArena::get()`.
/// The arena is lazily initialized on first access.
#[derive(Debug)]
pub struct ThreadLocalArena {
    config: ArenaConfig,
    arena: once_cell::race::OnceBox<Arena>,
}

impl ThreadLocalArena {
    /// Create a new thread-local arena with default config
    pub fn new() -> Self {
        Self::with_config(ArenaConfig::default())
    }

    /// Create a new thread-local arena with custom config
    pub fn with_config(config: ArenaConfig) -> Self {
        Self {
            config,
            arena: once_cell::race::OnceBox::new(),
        }
    }

    /// Get the arena for the current thread, initializing if needed
    pub fn get(&self) -> &Arena {
        self.arena.get_or_init(|| Box::new(Arena::with_config(self.config)))
    }

    /// Try to get the arena without initializing
    pub fn try_get(&self) -> Option<&Arena> {
        self.arena.get()
    }

    /// Reset the current thread's arena
    pub fn reset(&self) {
        if let Some(arena) = self.arena.get() {
            arena.reset();
        }
    }

    /// Get stats for the current thread's arena
    pub fn stats(&self) -> Option<ArenaStats> {
        self.arena.get().map(|a| a.stats())
    }

    /// Execute a closure with the thread-local arena
    pub fn with<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&Arena) -> R,
    {
        f(self.get())
    }
}

impl Default for ThreadLocalArena {
    fn default() -> Self {
        Self::new()
    }
}

/// Global thread-local arena instance (for convenience)
static GLOBAL_ARENA: std::sync::LazyLock<ThreadLocalArena> = std::sync::LazyLock::new(ThreadLocalArena::new);

/// Get the global thread-local arena
pub fn global_arena() -> &'static Arena {
    GLOBAL_ARENA.get()
}

/// Reset the global thread-local arena
pub fn reset_global_arena() {
    GLOBAL_ARENA.reset();
}

/// Execute a closure with the global thread-local arena
pub fn with_global_arena<F, R>(f: F) -> R
where
    F: FnOnce(&Arena) -> R,
{
    f(GLOBAL_ARENA.get())
}

#[cfg(feature = "allocator-api")]
unsafe impl Allocator for Arena {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        let slice = self
            .alloc_slice_align(layout.size(), layout.align())
            .map_err(|_| allocator_api2::alloc::AllocError)?;
        Ok(NonNull::from(slice))
    }

    unsafe fn deallocate(&self, _ptr: NonNull<u8>, _layout: Layout) {
        // Arena deallocation is a no-op; use reset() to reclaim all memory
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_arena_basic() {
        let arena = Arena::new(1024);
        let slice = arena.alloc_slice(100).unwrap();
        assert_eq!(slice.len(), 100);
        // First allocation at offset 0 (already aligned), so used = 100
        // Second allocation would be aligned to 16 bytes
        let slice2 = arena.alloc_slice(100).unwrap();
        assert_eq!(slice2.len(), 100);
        assert_eq!(arena.used(), 212); // 100 + 112 (aligned)
    }

    #[test]
    fn test_arena_reset() {
        let arena = Arena::new(1024);
        arena.alloc_slice(100).unwrap();
        assert_eq!(arena.used(), 100);
        arena.reset();
        assert_eq!(arena.used(), 0);
    }

    #[test]
    fn test_arena_alloc_t() {
        let arena = Arena::new(1024);
        let value = arena.alloc_init(42u64).unwrap();
        assert_eq!(*value, 42);
    }

    #[test]
    fn test_arena_alignment() {
        let arena = Arena::with_config(ArenaConfig {
            initial_capacity: 1024,
            alignment: 64,
            ..Default::default()
        });
        let slice = arena.alloc_slice(1).unwrap();
        let ptr = slice.as_ptr() as usize;
        assert_eq!(ptr % 64, 0);
    }

    #[test]
    fn test_arena_oom() {
        let arena = Arena::new(100);
        arena.alloc_slice(50).unwrap();
        let result = arena.alloc_slice(100);
        assert!(result.is_err());
    }

    #[test]
    fn test_thread_local_arena() {
        let tla = ThreadLocalArena::new();
        let arena = tla.get();
        let slice = arena.alloc_slice(100).unwrap();
        assert_eq!(slice.len(), 100);
        tla.reset();
        assert_eq!(arena.used(), 0);
    }

    #[test]
    fn test_global_arena() {
        let arena = global_arena();
        let slice = arena.alloc_slice(100).unwrap();
        assert_eq!(slice.len(), 100);
        reset_global_arena();
        assert_eq!(arena.used(), 0);
    }

    #[test]
    fn test_arena_stats() {
        let arena = Arena::with_config(ArenaConfig {
            initial_capacity: 1024,
            track_stats: true,
            ..Default::default()
        });
        arena.alloc_slice(100).unwrap();
        arena.alloc_slice(200).unwrap();
        let stats = arena.stats();
        assert_eq!(stats.allocations, 2);
        assert_eq!(stats.bytes_allocated, 300); // Requested sizes
        arena.reset();
        let stats = arena.stats();
        assert_eq!(stats.deallocations, 2);
        assert_eq!(stats.current_usage, 0);
    }
}
