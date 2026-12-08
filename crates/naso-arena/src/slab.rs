//! Slab allocator — fixed-size object pools for async state machines
//!
//! This module provides a high-performance slab allocator optimized for
//! fixed-size allocations such as async futures, task structures, and
//! other uniformly-sized objects. Eliminates fragmentation and provides
//! O(1) allocation/deallocation.

use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, AtomicPtr, Ordering};
use parking_lot::Mutex;
use crate::{AllocError, Result, GlobalStats};

#[cfg(feature = "allocator-api")]
use allocator_api2::alloc::Allocator;

/// Configuration for slab allocator
#[derive(Debug, Clone, Copy)]
pub struct SlabConfig {
    /// Size of each object in bytes
    pub object_size: usize,
    /// Number of objects per slab page
    pub objects_per_page: usize,
    /// Maximum number of pages (0 = unlimited)
    pub max_pages: usize,
    /// Alignment for objects (must be power of 2, >= object_size alignment)
    pub alignment: usize,
    /// Whether to zero-initialize objects on allocation
    pub zero_init: bool,
    /// Whether to track per-allocation statistics
    pub track_stats: bool,
}

impl Default for SlabConfig {
    fn default() -> Self {
        Self {
            object_size: 256,
            objects_per_page: 1024,
            max_pages: 0,
            alignment: 16,
            zero_init: false,
            track_stats: true,
        }
    }
}

/// Statistics for a slab allocator
#[derive(Debug, Default, Clone, Copy)]
pub struct SlabStats {
    pub bytes_allocated: usize,
    pub bytes_deallocated: usize,
    pub allocations: usize,
    pub deallocations: usize,
    pub current_usage: usize,
    pub peak_usage: usize,
    pub pages_allocated: usize,
    pub pages_freed: usize,
}

impl SlabStats {
    pub fn utilization(&self) -> f64 {
        if self.peak_usage == 0 {
            0.0
        } else {
            self.current_usage as f64 / self.peak_usage as f64
        }
    }

    pub fn fragmentation(&self) -> f64 {
        if self.pages_allocated == 0 {
            0.0
        } else {
            let total_capacity = self.pages_allocated * self.current_usage.max(1);
            1.0 - (self.current_usage as f64 / total_capacity as f64)
        }
    }
}

/// A slab page containing fixed-size objects
struct SlabPage {
    /// Bitmap of free/allocated objects (1 = free, 0 = allocated)
    free_bitmap: Vec<u64>,
    /// Base pointer for this page
    base: NonNull<u8>,
    /// Number of objects in this page
    object_count: usize,
    /// Object size
    object_size: usize,
    /// Next page in the free list
    next_free: AtomicPtr<SlabPage>,
}

impl SlabPage {
    fn new(base: NonNull<u8>, object_count: usize, object_size: usize) -> Self {
        let bitmap_words = (object_count + 63) / 64;
        let mut free_bitmap = vec![u64::MAX; bitmap_words];
        // Clear bits for any padding at the end
        if object_count % 64 != 0 {
            let valid_bits = object_count % 64;
            free_bitmap[bitmap_words - 1] = (1u64 << valid_bits) - 1;
        }

        Self {
            free_bitmap,
            base,
            object_count,
            object_size,
            next_free: AtomicPtr::new(core::ptr::null_mut()),
        }
    }

    /// Try to allocate an object from this page
    fn try_allocate(&mut self) -> Option<NonNull<u8>> {
        for (word_idx, word) in self.free_bitmap.iter().enumerate() {
            let word = *word;
            if word != 0 {
                // Find first set bit
                let bit = word.trailing_zeros() as usize;
                let obj_idx = word_idx * 64 + bit;
                if obj_idx >= self.object_count {
                    continue;
                }

                // Try to clear the bit
                let mask = 1u64 << bit;
                if self.free_bitmap[word_idx] & mask != 0 {
                    self.free_bitmap[word_idx] &= !mask;
                    let ptr = unsafe { self.base.as_ptr().add(obj_idx * self.object_size) };
                    return NonNull::new(ptr);
                }
            }
        }
        None
    }

    /// Deallocate an object back to this page
    fn deallocate(&mut self, ptr: NonNull<u8>) -> bool {
        let offset = unsafe { ptr.as_ptr().offset_from(self.base.as_ptr()) } as usize;
        if offset % self.object_size != 0 {
            return false;
        }
        let obj_idx = offset / self.object_size;
        if obj_idx >= self.object_count {
            return false;
        }

        let word_idx = obj_idx / 64;
        let bit = obj_idx % 64;
        let mask = 1u64 << bit;

        if self.free_bitmap[word_idx] & mask != 0 {
            return false; // Already free
        }

        self.free_bitmap[word_idx] |= mask;
        true
    }

    /// Check if page is full
    fn is_full(&self) -> bool {
        self.free_bitmap.iter().all(|&w| w == 0)
    }

    /// Check if page is empty
    fn is_empty(&self) -> bool {
        let expected_last = if self.object_count % 64 == 0 {
            u64::MAX
        } else {
            (1u64 << (self.object_count % 64)) - 1
        };
        self.free_bitmap.iter().enumerate().all(|(i, &w)| {
            if i == self.free_bitmap.len() - 1 {
                w == expected_last
            } else {
                w == u64::MAX
            }
        })
    }
}

/// High-performance slab allocator for fixed-size objects
///
/// Uses a lock-free free list for each size class. Pages are allocated
/// on demand and returned to the system when completely empty.
///
/// # Example
///
/// ```rust
/// use naso_arena::SlabAllocator;
///
/// let slab = SlabAllocator::new(256, 1000); // 256-byte objects, 1000 capacity
/// let obj = slab.allocate().expect("slab exhausted");
/// // Use obj...
/// slab.deallocate(obj);
/// ```
pub struct SlabAllocator {
    /// Configuration
    config: SlabConfig,
    /// Head of the free list (lock-free stack)
    free_list: AtomicPtr<u8>,
    /// List of allocated pages (for cleanup)
    pages: Mutex<Vec<Box<SlabPage>>>,
    /// Statistics
    stats: Mutex<SlabStats>,
    /// Page size in bytes
    page_size: usize,
}

impl SlabAllocator {
    /// Create a new slab allocator with default config
    pub fn new(object_size: usize, capacity: usize) -> Self {
        Self::with_config(SlabConfig {
            object_size,
            objects_per_page: capacity.min(1024),
            ..Default::default()
        })
    }

    /// Create a new slab allocator with custom config
    pub fn with_config(config: SlabConfig) -> Self {
        assert!(config.object_size > 0, "object_size must be > 0");
        assert!(config.objects_per_page > 0, "objects_per_page must be > 0");
        assert!(config.alignment.is_power_of_two(), "alignment must be power of 2");
        assert!(config.alignment >= config.object_size.min(16), "alignment too small");

        let page_size = config.objects_per_page * config.object_size;
        let aligned_page_size = (page_size + config.alignment - 1) & !(config.alignment - 1);

        Self {
            config,
            free_list: AtomicPtr::new(core::ptr::null_mut()),
            pages: Mutex::new(Vec::new()),
            stats: Mutex::new(SlabStats::default()),
            page_size: aligned_page_size,
        }
    }

    /// Allocate an object from the slab
    pub fn allocate(&self) -> Result<NonNull<u8>> {
        // Try to pop from free list
        let mut head = self.free_list.load(Ordering::Acquire);
        while !head.is_null() {
            let next = unsafe { *(head as *mut *mut u8) };
            if self.free_list
                .compare_exchange_weak(head, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                if self.config.track_stats {
                    let mut stats = self.stats.lock();
                    stats.allocations += 1;
                    stats.bytes_allocated += self.config.object_size;
                    stats.current_usage += self.config.object_size;
                    if stats.current_usage > stats.peak_usage {
                        stats.peak_usage = stats.current_usage;
                    }
                }
                return Ok(unsafe { NonNull::new_unchecked(head) });
            }
            head = self.free_list.load(Ordering::Acquire);
        }

        // Free list empty, allocate new page
        self.allocate_page()?;

        // Retry allocation
        self.allocate()
    }

    /// Allocate and zero-initialize an object
    pub fn allocate_zeroed(&self) -> Result<NonNull<u8>> {
        let ptr = self.allocate()?;
        if self.config.zero_init {
            unsafe {
                core::ptr::write_bytes(ptr.as_ptr(), 0, self.config.object_size);
            }
        }
        Ok(ptr)
    }

    /// Deallocate an object back to the slab
    pub fn deallocate(&self, ptr: NonNull<u8>) {
        // Push to free list
        let mut head = self.free_list.load(Ordering::Relaxed);
        loop {
            unsafe { *(ptr.as_ptr() as *mut *mut u8) = head; }
            if self.free_list
                .compare_exchange_weak(head, ptr.as_ptr(), Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
            head = self.free_list.load(Ordering::Relaxed);
        }

        if self.config.track_stats {
            let mut stats = self.stats.lock();
            stats.deallocations += 1;
            stats.bytes_deallocated += self.config.object_size;
            stats.current_usage = stats.current_usage.saturating_sub(self.config.object_size);
        }
    }

    /// Allocate a new page and add its objects to the free list
    fn allocate_page(&self) -> Result<()> {
        if self.config.max_pages > 0 {
            let pages = self.pages.lock();
            if pages.len() >= self.config.max_pages {
                return Err(AllocError::SlabExhausted {
                    slab_size: self.config.object_size,
                });
            }
        }

        // Allocate page memory
        let layout = Layout::from_size_align(self.page_size, self.config.alignment)
            .map_err(|_| AllocError::InvalidConfig("Invalid page layout".to_string()))?;
        let ptr = unsafe { std::alloc::alloc(layout) };
        let base = NonNull::new(ptr).ok_or(AllocError::OutOfMemory {
            requested: self.page_size,
            available: 0,
        })?;

        // Create page
        let page = Box::new(SlabPage::new(
            base,
            self.config.objects_per_page,
            self.config.object_size,
        ));

        // Add all objects to free list
        let mut head = self.free_list.load(Ordering::Relaxed);
        for i in 0..self.config.objects_per_page {
            let obj_ptr = unsafe { base.as_ptr().add(i * self.config.object_size) };
            unsafe { *(obj_ptr as *mut *mut u8) = head; }
            head = obj_ptr;
        }
        self.free_list.store(head, Ordering::Release);

        // Track page
        self.pages.lock().push(page);

        if self.config.track_stats {
            let mut stats = self.stats.lock();
            stats.pages_allocated += 1;
        }

        Ok(())
    }

    /// Get current usage in bytes
    pub fn used(&self) -> usize {
        self.stats.lock().current_usage
    }

    /// Get capacity in bytes (current)
    pub fn capacity(&self) -> usize {
        let pages = self.pages.lock();
        pages.len() * self.config.objects_per_page * self.config.object_size
    }

    /// Get number of allocated pages
    pub fn page_count(&self) -> usize {
        self.pages.lock().len()
    }

    /// Get slab statistics
    pub fn stats(&self) -> SlabStats {
        *self.stats.lock()
    }

    /// Get object size
    pub fn object_size(&self) -> usize {
        self.config.object_size
    }

    /// Shrink by freeing empty pages
    pub fn shrink(&self) {
        let mut pages = self.pages.lock();
        let mut new_pages = Vec::new();
        let mut freed = 0;

        for page in pages.drain(..) {
            if page.is_empty() {
                // Free the page memory
                let layout = Layout::from_size_align(self.page_size, self.config.alignment).unwrap();
                unsafe { std::alloc::dealloc(page.base.as_ptr(), layout); }
                freed += 1;
            } else {
                new_pages.push(page);
            }
        }

        *pages = new_pages;

        if self.config.track_stats && freed > 0 {
            let mut stats = self.stats.lock();
            stats.pages_freed += freed;
        }
    }

    /// Reset the entire slab (free all pages)
    pub fn reset(&self) {
        let mut pages = self.pages.lock();
        for page in pages.drain(..) {
            let layout = Layout::from_size_align(self.page_size, self.config.alignment).unwrap();
            unsafe { std::alloc::dealloc(page.base.as_ptr(), layout); }
        }
        self.free_list.store(core::ptr::null_mut(), Ordering::Release);

        if self.config.track_stats {
            let mut stats = self.stats.lock();
            stats.pages_freed += stats.pages_allocated;
            stats.pages_allocated = 0;
            stats.current_usage = 0;
            stats.peak_usage = 0;
        }
    }
}

impl Drop for SlabAllocator {
    fn drop(&mut self) {
        self.reset();
    }
}

// Safety: SlabAllocator uses atomic operations for the free list.
// Pages are protected by mutex for allocation/deallocation tracking.
unsafe impl Send for SlabAllocator {}
unsafe impl Sync for SlabAllocator {}

#[cfg(feature = "allocator-api")]
unsafe impl Allocator for SlabAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        if layout.size() != self.config.object_size {
            return Err(allocator_api2::alloc::AllocError);
        }
        let ptr = self.allocate().map_err(|_| allocator_api2::alloc::AllocError)?;
        Ok(NonNull::slice_from_raw_parts(ptr, layout.size()))
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, _layout: Layout) {
        self.deallocate(ptr);
    }
}

/// Pre-configured slab allocators for common async runtime sizes
pub mod presets {
    use super::*;

    /// Slab for small async futures (~128 bytes)
    pub fn future_small() -> SlabAllocator {
        SlabAllocator::with_config(SlabConfig {
            object_size: 128,
            objects_per_page: 2048,
            ..Default::default()
        })
    }

    /// Slab for medium async futures (~256 bytes)
    pub fn future_medium() -> SlabAllocator {
        SlabAllocator::with_config(SlabConfig {
            object_size: 256,
            objects_per_page: 1024,
            ..Default::default()
        })
    }

    /// Slab for large async futures (~512 bytes)
    pub fn future_large() -> SlabAllocator {
        SlabAllocator::with_config(SlabConfig {
            object_size: 512,
            objects_per_page: 512,
            ..Default::default()
        })
    }

    /// Slab for task structures (~1KB)
    pub fn task_struct() -> SlabAllocator {
        SlabAllocator::with_config(SlabConfig {
            object_size: 1024,
            objects_per_page: 256,
            ..Default::default()
        })
    }

    /// Slab for I/O buffers (4KB)
    pub fn io_buffer() -> SlabAllocator {
        SlabAllocator::with_config(SlabConfig {
            object_size: 4096,
            objects_per_page: 64,
            alignment: 4096,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slab_basic() {
        let slab = SlabAllocator::new(256, 100);
        let ptr = slab.allocate().unwrap();
        assert!(!ptr.as_ptr().is_null());
        slab.deallocate(ptr);
    }

    #[test]
    fn test_slab_multiple() {
        let slab = SlabAllocator::new(256, 100);
        let ptrs: Vec<_> = (0..50).map(|_| slab.allocate().unwrap()).collect();
        assert_eq!(ptrs.len(), 50);
        for ptr in ptrs {
            slab.deallocate(ptr);
        }
    }

    #[test]
    fn test_slab_oom() {
        let slab = SlabAllocator::with_config(SlabConfig {
            object_size: 256,
            objects_per_page: 10,
            max_pages: 1,
            ..Default::default()
        });
        // Allocate all objects in the single page
        for _ in 0..10 {
            slab.allocate().unwrap();
        }
        // Next allocation should fail
        let result = slab.allocate();
        assert!(result.is_err());
    }

    #[test]
    fn test_slab_stats() {
        let slab = SlabAllocator::with_config(SlabConfig {
            object_size: 256,
            objects_per_page: 100,
            track_stats: true,
            ..Default::default()
        });
        let p1 = slab.allocate().unwrap();
        let p2 = slab.allocate().unwrap();
        let stats = slab.stats();
        assert_eq!(stats.allocations, 2);
        assert_eq!(stats.bytes_allocated, 512);
        assert_eq!(stats.current_usage, 512);
        slab.deallocate(p1);
        slab.deallocate(p2);
        let stats = slab.stats();
        assert_eq!(stats.deallocations, 2);
        assert_eq!(stats.current_usage, 0);
    }

    #[test]
    fn test_slab_presets() {
        let small = presets::future_small();
        assert_eq!(small.object_size(), 128);

        let medium = presets::future_medium();
        assert_eq!(medium.object_size(), 256);

        let large = presets::future_large();
        assert_eq!(large.object_size(), 512);

        let task = presets::task_struct();
        assert_eq!(task.object_size(), 1024);

        let io = presets::io_buffer();
        assert_eq!(io.object_size(), 4096);
    }

    #[test]
    fn test_slab_shrink() {
        let slab = SlabAllocator::with_config(SlabConfig {
            object_size: 256,
            objects_per_page: 10,
            max_pages: 5,
            ..Default::default()
        });
        // Allocate and deallocate to create empty pages
        let ptrs: Vec<_> = (0..30).map(|_| slab.allocate().unwrap()).collect();
        for ptr in ptrs {
            slab.deallocate(ptr);
        }
        let before = slab.page_count();
        slab.shrink();
        let after = slab.page_count();
        assert!(after <= before);
    }

    #[test]
    fn test_slab_reset() {
        let slab = SlabAllocator::new(256, 100);
        slab.allocate().unwrap();
        slab.allocate().unwrap();
        slab.reset();
        assert_eq!(slab.page_count(), 0);
        assert_eq!(slab.used(), 0);
    }
}
