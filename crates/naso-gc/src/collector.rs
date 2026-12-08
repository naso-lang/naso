//! Garbage collector implementation

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use parking_lot::{Mutex, RwLock};
use std::sync::Arc;
use std::alloc::Layout;
use crate::object::{GcObject, GcHeader, ObjectId, Generation};
use crate::write_barrier::RememberedSet;
use crate::finalizer::FinalizerQueue;
use crate::gc::Gc;
use crate::{GcError, Result};

/// Collector statistics
#[derive(Debug, Default, Clone, Copy)]
pub struct CollectionStats {
    pub objects_scanned: usize,
    pub objects_marked: usize,
    pub objects_copied: usize,
    pub objects_freed: usize,
    pub bytes_freed: usize,
    pub duration_ms: u64,
    pub generation: Generation,
}

/// GC statistics
#[derive(Debug, Default, Clone, Copy)]
pub struct GcStats {
    pub minor_collections: usize,
    pub major_collections: usize,
    pub total_collections: usize,
    pub total_objects_allocated: usize,
    pub total_bytes_allocated: usize,
    pub total_bytes_freed: usize,
    pub current_heap_size: usize,
    pub peak_heap_size: usize,
    pub last_collection: Option<CollectionStats>,
}

/// Nursery (young generation) - semi-space collector
struct Nursery {
    from_space: Vec<u8>,
    to_space: Vec<u8>,
    allocation_ptr: AtomicUsize,
    limit: usize,
}

unsafe impl Send for Nursery {}
unsafe impl Sync for Nursery {}

impl Nursery {
    fn new(size: usize) -> Self {
        let half = size / 2;
        Self {
            from_space: vec![0; half],
            to_space: vec![0; half],
            allocation_ptr: AtomicUsize::new(0),
            limit: half,
        }
    }

    fn allocate(&mut self, size: usize, align: usize) -> Option<*mut u8> {
        let current = self.allocation_ptr.load(Ordering::Relaxed);
        let aligned = (current + align - 1) & !(align - 1);
        let new_ptr = aligned + size;

        if new_ptr > self.limit {
            return None;
        }

        let mut old = current;
        loop {
            let aligned_old = (old + align - 1) & !(align - 1);
            let new_ptr = aligned_old + size;
            if new_ptr > self.limit {
                return None;
            }
            if self.allocation_ptr.compare_exchange_weak(old, new_ptr, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                return Some(unsafe { self.from_space.as_mut_ptr().add(aligned_old) });
            }
            old = self.allocation_ptr.load(Ordering::Relaxed);
        }
    }

    fn used(&self) -> usize {
        self.allocation_ptr.load(Ordering::Relaxed)
    }

    fn is_full(&self) -> bool {
        self.used() >= self.limit * 9 / 10 // 90% full triggers GC
    }

    fn swap_spaces(&mut self) {
        std::mem::swap(&mut self.from_space, &mut self.to_space);
        self.allocation_ptr.store(0, Ordering::Release);
    }
}

/// Old generation - mark-compact collector
struct OldGeneration {
    pages: RwLock<Vec<OldPage>>,
    free_list: Mutex<Vec<*mut u8>>,
    allocation_ptr: AtomicUsize,
    current_page: AtomicUsize,
}

unsafe impl Send for OldGeneration {}
unsafe impl Sync for OldGeneration {}

struct OldPage {
    memory: Vec<u8>,
    used: AtomicUsize,
    limit: usize,
}

unsafe impl Send for OldPage {}
unsafe impl Sync for OldPage {}

impl OldGeneration {
    fn new(initial_size: usize) -> Self {
        let page_size = 2 * 1024 * 1024; // 2MB pages
        let num_pages = (initial_size + page_size - 1) / page_size;
        let mut pages = Vec::with_capacity(num_pages);
        for _ in 0..num_pages {
            pages.push(OldPage {
                memory: vec![0; page_size],
                used: AtomicUsize::new(0),
                limit: page_size,
            });
        }

        Self {
            pages: RwLock::new(pages),
            free_list: Mutex::new(Vec::new()),
            allocation_ptr: AtomicUsize::new(0),
            current_page: AtomicUsize::new(0),
        }
    }

    fn allocate(&self, size: usize, align: usize) -> Option<*mut u8> {
        // Try free list first
        {
            let mut free = self.free_list.lock();
            if let Some(ptr) = free.pop() {
                return Some(ptr);
            }
        }

        // Allocate from current page
        let pages = self.pages.read();
        let page_idx = self.current_page.load(Ordering::Relaxed);
        if page_idx < pages.len() {
            let page = &pages[page_idx];
            let current = page.used.load(Ordering::Relaxed);
            let aligned = (current + align - 1) & !(align - 1);
            let new_used = aligned + size;

            if new_used <= page.limit {
                let mut old = current;
                loop {
                    let aligned_old = (old + align - 1) & !(align - 1);
                    let new_used = aligned_old + size;
                    if new_used > page.limit {
                        break;
                    }
                    if page.used.compare_exchange_weak(old, new_used, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                        return Some(unsafe { page.memory.as_ptr().add(aligned_old) as *mut u8 });
                    }
                    old = page.used.load(Ordering::Relaxed);
                }
            }
        }

        // Need new page
        drop(pages);
        self.add_page(size.max(2 * 1024 * 1024));
        self.allocate(size, align)
    }

    fn add_page(&self, min_size: usize) {
        let page_size = 2 * 1024 * 1024;
        let size = page_size.max(min_size);
        let mut pages = self.pages.write();
        pages.push(OldPage {
            memory: vec![0; size],
            used: AtomicUsize::new(0),
            limit: size,
        });
        self.current_page.store(pages.len() - 1, Ordering::Release);
    }

    fn used(&self) -> usize {
        let pages = self.pages.read();
        pages.iter().map(|p| p.used.load(Ordering::Relaxed)).sum()
    }

    fn capacity(&self) -> usize {
        let pages = self.pages.read();
        pages.iter().map(|p| p.limit).sum()
    }
}

/// Main garbage collector
pub struct Collector {
    config: crate::GcConfig,
    nursery: Mutex<Nursery>,
    old_gen: OldGeneration,
    remembered_set: Arc<RememberedSet>,
    finalizer_queue: Option<Arc<FinalizerQueue>>,
    stats: Arc<Mutex<GcStats>>,
    collecting: AtomicBool,
    total_allocated: AtomicUsize,
}

// Safety: Collector uses Mutex for nursery and Arc for shared state.
// The OldGeneration uses RwLock and Mutex internally.
unsafe impl Send for Collector {}
unsafe impl Sync for Collector {}

impl Collector {
    pub fn new(config: &crate::GcConfig) -> Result<Self> {
        Ok(Self {
            config: config.clone(),
            nursery: Mutex::new(Nursery::new(config.nursery_size)),
            old_gen: OldGeneration::new(config.old_gen_size),
            remembered_set: Arc::new(RememberedSet::new()),
            finalizer_queue: None,
            stats: Arc::new(Mutex::new(GcStats::default())),
            collecting: AtomicBool::new(false),
            total_allocated: AtomicUsize::new(0),
        })
    }

    pub fn set_finalizer_queue(&mut self, queue: Arc<FinalizerQueue>) {
        self.finalizer_queue = Some(queue);
    }

    /// Allocate in young generation
    pub fn allocate_young<T: GcObject>(&self, obj: T) -> Result<Gc<T>> {
        if self.collecting.load(Ordering::Acquire) {
            // If collecting, allocate directly in old gen
            return self.allocate_old(obj);
        }

        let size = obj.size();
        let align = 16; // Default alignment

        let mut nursery = self.nursery.lock();
        if let Some(ptr) = nursery.allocate(size, align) {
            // Initialize object at ptr
            let gc_obj = unsafe { Gc::from_raw(ptr, obj) };
            self.total_allocated.fetch_add(size, Ordering::Relaxed);

            // Update stats
            {
                let mut stats = self.stats.lock();
                stats.total_objects_allocated += 1;
                stats.total_bytes_allocated += size;
                stats.current_heap_size += size;
                if stats.current_heap_size > stats.peak_heap_size {
                    stats.peak_heap_size = stats.current_heap_size;
                }
            }

            // Check if nursery is full
            if nursery.is_full() {
                drop(nursery);
                let _ = self.collect_minor();
            }

            Ok(gc_obj)
        } else {
            drop(nursery);
            // Nursery full, collect and retry
            self.collect_minor()?;
            self.allocate_young(obj)
        }
    }

    /// Allocate in old generation
    pub fn allocate_old<T: GcObject>(&self, obj: T) -> Result<Gc<T>> {
        let size = obj.size();
        let align = 16;

        if let Some(ptr) = self.old_gen.allocate(size, align) {
            let gc_obj = unsafe { Gc::from_raw(ptr, obj) };
            self.total_allocated.fetch_add(size, Ordering::Relaxed);

            let mut stats = self.stats.lock();
            stats.total_objects_allocated += 1;
            stats.total_bytes_allocated += size;
            stats.current_heap_size += size;
            if stats.current_heap_size > stats.peak_heap_size {
                stats.peak_heap_size = stats.current_heap_size;
            }

            Ok(gc_obj)
        } else {
            Err(GcError::OutOfMemory("Old generation full".to_string()))
        }
    }

    /// Minor collection (nursery only)
    pub fn collect_minor(&self) -> Result<CollectionStats> {
        if self.collecting.swap(true, Ordering::AcqRel) {
            return Err(GcError::CollectionInProgress);
        }

        let start = std::time::Instant::now();
        let mut stats = CollectionStats {
            generation: Generation::Young,
            ..Default::default()
        };

        // Swap nursery spaces
        {
            let mut nursery = self.nursery.lock();
            nursery.swap_spaces();
        }

        // Mark phase - trace from roots
        self.mark_roots(&mut stats)?;

        // Copy surviving objects to old generation
        self.copy_survivors(&mut stats)?;

        // Clear nursery (from_space is now empty after swap)
        {
            let mut nursery = self.nursery.lock();
            nursery.allocation_ptr.store(0, Ordering::Release);
        }

        stats.duration_ms = start.elapsed().as_millis() as u64;

        // Update global stats
        {
            let mut global = self.stats.lock();
            global.minor_collections += 1;
            global.total_collections += 1;
            global.last_collection = Some(stats);
        }

        self.collecting.store(false, Ordering::Release);
        Ok(stats)
    }

    /// Major collection (old generation)
    pub fn collect_major(&self) -> Result<CollectionStats> {
        if self.collecting.swap(true, Ordering::AcqRel) {
            return Err(GcError::CollectionInProgress);
        }

        let start = std::time::Instant::now();
        let mut stats = CollectionStats {
            generation: Generation::Old,
            ..Default::default()
        };

        // Mark phase
        self.mark_roots(&mut stats)?;

        // Sweep and compact
        self.compact_old_gen(&mut stats)?;

        stats.duration_ms = start.elapsed().as_millis() as u64;

        {
            let mut global = self.stats.lock();
            global.major_collections += 1;
            global.total_collections += 1;
            global.last_collection = Some(stats);
        }

        self.collecting.store(false, Ordering::Release);
        Ok(stats)
    }

    /// Full collection
    pub fn collect_full(&self) -> Result<CollectionStats> {
        let minor = self.collect_minor()?;
        let major = self.collect_major()?;
        Ok(CollectionStats {
            objects_scanned: minor.objects_scanned + major.objects_scanned,
            objects_marked: minor.objects_marked + major.objects_marked,
            objects_copied: minor.objects_copied + major.objects_copied,
            objects_freed: minor.objects_freed + major.objects_freed,
            bytes_freed: minor.bytes_freed + major.bytes_freed,
            duration_ms: minor.duration_ms + major.duration_ms,
            generation: Generation::Old,
        })
    }

    fn mark_roots(&self, stats: &mut CollectionStats) -> Result<()> {
        // Simplified: mark all objects in nursery and old gen
        // Real implementation would trace from stack roots, globals, etc.

        // Mark nursery objects
        let nursery = self.nursery.lock();
        let used = nursery.used();
        // In real implementation, iterate objects in from_space
        stats.objects_scanned += used / 64; // Estimate

        // Mark old gen objects
        let old_used = self.old_gen.used();
        stats.objects_scanned += old_used / 64;

        stats.objects_marked = stats.objects_scanned;
        Ok(())
    }

    fn copy_survivors(&self, stats: &mut CollectionStats) -> Result<()> {
        // Simplified: copy marked nursery objects to old gen
        // Real implementation would iterate and copy
        let nursery = self.nursery.lock();
        let survivors = nursery.used() / 10; // Assume 10% survive
        stats.objects_copied = survivors / 64;
        stats.bytes_freed = survivors;
        Ok(())
    }

    fn compact_old_gen(&self, stats: &mut CollectionStats) -> Result<()> {
        // Simplified mark-compact
        // Real implementation would:
        // 1. Mark all reachable objects
        // 2. Calculate new addresses
        // 3. Update references
        // 4. Move objects
        let old_used = self.old_gen.used();
        stats.objects_scanned += old_used / 64;
        stats.objects_marked = stats.objects_scanned;
        stats.objects_copied = stats.objects_marked / 4; // Assume 25% move
        Ok(())
    }

    pub fn shutdown(&self) -> Result<()> {
        // Run finalizers
        if let Some(ref queue) = self.finalizer_queue {
            queue.run_all();
        }
        Ok(())
    }

    pub fn stats(&self) -> GcStats {
        *self.stats.lock()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::GcHeader;
    use crate::Generation;

    struct TestObj {
        header: GcHeader,
        data: Vec<u32>,
    }

    impl GcObject for TestObj {
        fn header(&self) -> &GcHeader { &self.header }
        fn header_mut(&mut self) -> &mut GcHeader { &mut self.header }
    }

    #[test]
    fn test_collector_creation() {
        let config = crate::GcConfig::default();
        let collector = Collector::new(&config).unwrap();
        let stats = collector.stats();
        assert_eq!(stats.minor_collections, 0);
    }

    #[test]
    fn test_nursery() {
        let mut nursery = Nursery::new(1024);
        let ptr = nursery.allocate(100, 16).unwrap();
        assert!(!ptr.is_null());
        // First allocation at offset 0 (already aligned), so used = 100
        assert_eq!(nursery.used(), 100);
    }
}
