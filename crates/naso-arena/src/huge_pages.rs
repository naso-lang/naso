//! Huge page allocator — 2MB/1GB page support for TLB optimization
//!
//! This module provides an allocator backed by huge pages (2MB or 1GB)
//! for hot data structures that benefit from reduced TLB misses.
//! Requires appropriate system configuration (hugetlbfs, capabilities).

use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, AtomicPtr, Ordering};
use parking_lot::Mutex;
use crate::{AllocError, Result, GlobalStats};

#[cfg(feature = "allocator-api")]
use allocator_api2::alloc::Allocator;

/// Huge page size options
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HugePageSize {
    /// 2MB huge pages (standard on most systems)
    Size2MB = 2 * 1024 * 1024,
    /// 1GB huge pages (requires specific hardware/kernel support)
    Size1GB = 1024 * 1024 * 1024,
}

impl HugePageSize {
    pub fn bytes(self) -> usize {
        self as usize
    }

    pub fn from_bytes(bytes: usize) -> Option<Self> {
        match bytes {
            val if val == 2 * 1024 * 1024 => Some(Self::Size2MB),
            val if val == 1024 * 1024 * 1024 => Some(Self::Size1GB),
            _ => None,
        }
    }
}

/// Configuration for huge page allocator
#[derive(Debug, Clone, Copy)]
pub struct HugePageConfig {
    /// Huge page size to use
    pub page_size: HugePageSize,
    /// Number of pages to pre-allocate (0 = allocate on demand)
    pub preallocate_pages: usize,
    /// Maximum number of pages (0 = unlimited)
    pub max_pages: usize,
    /// NUMA node to allocate on (-1 = any)
    pub numa_node: i32,
    /// Whether to track per-allocation statistics
    pub track_stats: bool,
}

impl Default for HugePageConfig {
    fn default() -> Self {
        Self {
            page_size: HugePageSize::Size2MB,
            preallocate_pages: 0,
            max_pages: 0,
            numa_node: -1,
            track_stats: true,
        }
    }
}

/// Statistics for huge page allocator
#[derive(Debug, Default, Clone, Copy)]
pub struct HugePageStats {
    pub bytes_allocated: usize,
    pub bytes_deallocated: usize,
    pub allocations: usize,
    pub deallocations: usize,
    pub current_usage: usize,
    pub peak_usage: usize,
    pub pages_allocated: usize,
    pub pages_freed: usize,
    pub tlb_miss_estimate: usize,
}

impl HugePageStats {
    pub fn utilization(&self) -> f64 {
        if self.peak_usage == 0 {
            0.0
        } else {
            self.current_usage as f64 / self.peak_usage as f64
        }
    }
}

/// A huge page region
struct HugePageRegion {
    base: NonNull<u8>,
    size: usize,
    offset: AtomicUsize,
    next: AtomicPtr<HugePageRegion>,
}

impl HugePageRegion {
    fn new(base: NonNull<u8>, size: usize) -> Self {
        Self {
            base,
            size,
            offset: AtomicUsize::new(0),
            next: AtomicPtr::new(core::ptr::null_mut()),
        }
    }

    fn try_allocate(&self, size: usize, align: usize) -> Option<NonNull<u8>> {
        let current = self.offset.load(Ordering::Relaxed);
        let aligned = (current + align - 1) & !(align - 1);
        let new_offset = aligned + size;

        if new_offset > self.size {
            return None;
        }

        // CAS loop
        let mut old = current;
        loop {
            let aligned_old = (old + align - 1) & !(align - 1);
            let new_offset = aligned_old + size;
            if new_offset > self.size {
                return None;
            }
            match self.offset.compare_exchange_weak(
                old,
                new_offset,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let ptr = unsafe { self.base.as_ptr().add(aligned_old) };
                    return NonNull::new(ptr);
                }
                Err(actual) => old = actual,
            }
        }
    }

    fn can_fit(&self, size: usize, align: usize) -> bool {
        let current = self.offset.load(Ordering::Relaxed);
        let aligned = (current + align - 1) & !(align - 1);
        aligned + size <= self.size
    }

    fn used(&self) -> usize {
        self.offset.load(Ordering::Relaxed)
    }

    fn is_empty(&self) -> bool {
        self.offset.load(Ordering::Relaxed) == 0
    }
}

/// Huge page allocator for TLB-friendly allocations
///
/// Allocates memory using huge pages (2MB or 1GB) which dramatically
/// reduces TLB misses for large, hot data structures.
///
/// # Requirements
///
/// - Linux: `hugetlbfs` mounted, or `CAP_IPC_LOCK` + `/proc/sys/vm/nr_hugepages`
/// - Or: Transparent Huge Pages (THP) enabled (less deterministic)
///
/// # Example
///
/// ```rust,no_run
/// use naso_arena::{HugePageAllocator, HugePageConfig, HugePageSize};
///
/// let config = HugePageConfig {
///     page_size: HugePageSize::Size2MB,
///     preallocate_pages: 4,
///     ..Default::default()
/// };
/// let huge = HugePageAllocator::new(config).expect("huge pages unavailable");
/// let hot_data = huge.allocate(64 * 1024).expect("allocation failed");
/// // Use hot_data...
/// huge.deallocate(hot_data, 64 * 1024);
/// ```
pub struct HugePageAllocator {
    config: HugePageConfig,
    regions: AtomicPtr<HugePageRegion>,
    free_list: AtomicPtr<u8>, // For deallocated chunks (simplified)
    stats: Mutex<HugePageStats>,
}

impl HugePageAllocator {
    /// Create a new huge page allocator with default config
    pub fn new(config: HugePageConfig) -> Result<Self> {
        let allocator = Self {
            config,
            regions: AtomicPtr::new(core::ptr::null_mut()),
            free_list: AtomicPtr::new(core::ptr::null_mut()),
            stats: Mutex::new(HugePageStats::default()),
        };

        // Pre-allocate if requested
        if config.preallocate_pages > 0 {
            for _ in 0..config.preallocate_pages {
                allocator.allocate_region()?;
            }
        }

        Ok(allocator)
    }

    /// Create with default config (2MB pages)
    pub fn default() -> Result<Self> {
        Self::new(HugePageConfig::default())
    }

    /// Allocate a new huge page region
    fn allocate_region(&self) -> Result<()> {
        if self.config.max_pages > 0 {
            let stats = self.stats.lock();
            if stats.pages_allocated >= self.config.max_pages {
                return Err(AllocError::OutOfMemory {
                    requested: self.config.page_size.bytes(),
                    available: 0,
                });
            }
        }

        let page_size = self.config.page_size.bytes();
        let layout = Layout::from_size_align(page_size, page_size)
            .map_err(|_| AllocError::InvalidConfig("Invalid huge page layout".to_string()))?;

        // Try to allocate with huge pages
        let ptr = unsafe {
            #[cfg(target_os = "linux")]
            {
                // Use mmap with MAP_HUGETLB flag
                use libc::{mmap, MAP_HUGETLB, MAP_PRIVATE, MAP_ANONYMOUS, PROT_READ, PROT_WRITE};
                let flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_HUGETLB | PROT_READ | PROT_WRITE;
                // Add huge page size flag (2MB = 21, 1GB = 30)
                let shift = match self.config.page_size {
                    HugePageSize::Size2MB => 21,
                    HugePageSize::Size1GB => 30,
                };
                let flags = flags | (shift << 26); // MAP_HUGE_SHIFT
                mmap(core::ptr::null_mut(), page_size, PROT_READ | PROT_WRITE, flags, -1, 0)
            }
            #[cfg(not(target_os = "linux"))]
            {
                // Fallback to regular allocation on non-Linux
                std::alloc::alloc(layout)
            }
        };

        if ptr.is_null() || ptr as usize == libc::MAP_FAILED as usize {
            return Err(AllocError::HugePagesUnavailable(
                "Failed to allocate huge page. Check hugetlbfs configuration and permissions.".to_string()
            ));
        }

        let base = NonNull::new(ptr as *mut u8).unwrap();
        let region = Box::new(HugePageRegion::new(base, page_size));
        let region_ptr = Box::into_raw(region);

        // Add to regions list
        let mut head = self.regions.load(Ordering::Relaxed);
        loop {
            unsafe { (*region_ptr).next.store(head, Ordering::Relaxed); }
            if self.regions
                .compare_exchange_weak(head, region_ptr, Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
            head = self.regions.load(Ordering::Relaxed);
        }

        if self.config.track_stats {
            let mut stats = self.stats.lock();
            stats.pages_allocated += 1;
        }

        Ok(())
    }

    /// Allocate memory from huge pages
    pub fn allocate(&self, size: usize) -> Result<NonNull<u8>> {
        self.allocate_align(size, 64) // Default 64-byte alignment
    }

    /// Allocate with specific alignment
    pub fn allocate_align(&self, size: usize, align: usize) -> Result<NonNull<u8>> {
        assert!(align.is_power_of_two(), "alignment must be power of 2");

        // Try existing regions
        let mut region_ptr = self.regions.load(Ordering::Acquire);
        while !region_ptr.is_null() {
            let region = unsafe { &*region_ptr };
            if let Some(ptr) = region.try_allocate(size, align) {
                if self.config.track_stats {
                    let mut stats = self.stats.lock();
                    stats.allocations += 1;
                    stats.bytes_allocated += size;
                    stats.current_usage += size;
                    if stats.current_usage > stats.peak_usage {
                        stats.peak_usage = stats.current_usage;
                    }
                }
                return Ok(ptr);
            }
            region_ptr = region.next.load(Ordering::Acquire);
        }

        // No existing region has space, allocate new one
        self.allocate_region()?;

        // Retry
        self.allocate_align(size, align)
    }

    /// Deallocate memory (returns to free list for reuse)
    pub fn deallocate(&self, ptr: NonNull<u8>, size: usize) {
        // For simplicity, we just track stats and add to free list
        // A full implementation would track which region the ptr belongs to
        // and potentially return it to that region's free space

        // Add to global free list (lock-free stack)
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
            stats.bytes_deallocated += size;
            stats.current_usage = stats.current_usage.saturating_sub(size);
        }
    }

    /// Get current usage in bytes
    pub fn used(&self) -> usize {
        self.stats.lock().current_usage
    }

    /// Get total allocated huge page bytes
    pub fn total_allocated(&self) -> usize {
        let stats = self.stats.lock();
        stats.pages_allocated * self.config.page_size.bytes()
    }

    /// Get number of allocated huge pages
    pub fn page_count(&self) -> usize {
        self.stats.lock().pages_allocated
    }

    /// Get statistics
    pub fn stats(&self) -> HugePageStats {
        *self.stats.lock()
    }

    /// Check if huge pages are available on the system
    pub fn is_available() -> bool {
        #[cfg(target_os = "linux")]
        {
            // Check /proc/sys/vm/nr_hugepages
            if let Ok(content) = std::fs::read_to_string("/proc/sys/vm/nr_hugepages") {
                if let Ok(nr) = content.trim().parse::<usize>() {
                    return nr > 0;
                }
            }
            // Check hugetlbfs mounts
            if let Ok(content) = std::fs::read_to_string("/proc/mounts") {
                return content.lines().any(|line| line.contains("hugetlbfs"));
            }
            false
        }
        #[cfg(not(target_os = "linux"))]
        {
            false // Not supported on non-Linux yet
        }
    }

    /// Get huge page size from system
    pub fn system_page_size() -> Option<HugePageSize> {
        #[cfg(target_os = "linux")]
        {
            if let Ok(content) = std::fs::read_to_string("/proc/meminfo") {
                for line in content.lines() {
                    if line.starts_with("Hugepagesize:") {
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.len() >= 2 {
                            if let Ok(kb) = parts[1].parse::<usize>() {
                                return HugePageSize::from_bytes(kb * 1024);
                            }
                        }
                    }
                }
            }
            None
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Reset the allocator (free all regions)
    pub fn reset(&self) {
        let mut region_ptr = self.regions.swap(core::ptr::null_mut(), Ordering::AcqRel);
        while !region_ptr.is_null() {
            let region = unsafe { Box::from_raw(region_ptr) };
            let page_size = self.config.page_size.bytes();
            let layout = Layout::from_size_align(page_size, page_size).unwrap();
            unsafe { std::alloc::dealloc(region.base.as_ptr(), layout); }
            region_ptr = region.next.load(Ordering::Relaxed);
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

impl Drop for HugePageAllocator {
    fn drop(&mut self) {
        self.reset();
    }
}

// Safety: HugePageAllocator uses atomic operations for region management.
unsafe impl Send for HugePageAllocator {}
unsafe impl Sync for HugePageAllocator {}

#[cfg(feature = "allocator-api")]
unsafe impl Allocator for HugePageAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, allocator_api2::alloc::AllocError> {
        let ptr = self
            .allocate_align(layout.size(), layout.align())
            .map_err(|_| allocator_api2::alloc::AllocError)?;
        Ok(NonNull::slice_from_raw_parts(ptr, layout.size()))
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.deallocate(ptr, layout.size());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_huge_page_size() {
        assert_eq!(HugePageSize::Size2MB.bytes(), 2 * 1024 * 1024);
        assert_eq!(HugePageSize::Size1GB.bytes(), 1024 * 1024 * 1024);
        assert_eq!(HugePageSize::from_bytes(2 * 1024 * 1024), Some(HugePageSize::Size2MB));
        assert_eq!(HugePageSize::from_bytes(1024 * 1024 * 1024), Some(HugePageSize::Size1GB));
        assert_eq!(HugePageSize::from_bytes(4096), None);
    }

    #[test]
    fn test_huge_page_config_default() {
        let config = HugePageConfig::default();
        assert_eq!(config.page_size, HugePageSize::Size2MB);
        assert_eq!(config.preallocate_pages, 0);
        assert_eq!(config.numa_node, -1);
    }

    #[test]
    #[ignore = "requires huge pages configured on system"]
    fn test_huge_page_allocator() {
        if !HugePageAllocator::is_available() {
            return;
        }
        let huge = HugePageAllocator::default().unwrap();
        let ptr = huge.allocate(1024).unwrap();
        assert!(!ptr.as_ptr().is_null());
        huge.deallocate(ptr, 1024);
    }

    #[test]
    fn test_huge_page_stats() {
        let stats = HugePageStats::default();
        assert_eq!(stats.utilization(), 0.0);
    }
}
