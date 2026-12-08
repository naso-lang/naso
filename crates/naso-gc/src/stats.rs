//! GC statistics and monitoring

use core::sync::atomic::{AtomicUsize, AtomicU64, Ordering};
use parking_lot::Mutex;
use crate::object::Generation;
use crate::collector::CollectionStats;

/// Detailed GC statistics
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
    pub promotion_rate: f64,
    pub fragmentation: f64,
    pub allocation_rate: f64, // bytes/sec
    pub collection_overhead: f64, // % of time in GC
}

impl GcStats {
    pub fn heap_utilization(&self) -> f64 {
        if self.peak_heap_size == 0 {
            0.0
        } else {
            self.current_heap_size as f64 / self.peak_heap_size as f64
        }
    }

    pub fn collection_frequency(&self) -> f64 {
        // Collections per second (would need time tracking)
        0.0
    }
}

/// Per-generation statistics
#[derive(Debug, Default, Clone, Copy)]
pub struct GenerationStats {
    pub generation: Generation,
    pub collections: usize,
    pub objects_allocated: usize,
    pub bytes_allocated: usize,
    pub bytes_freed: usize,
    pub current_size: usize,
    pub peak_size: usize,
    pub promotion_count: usize,
    pub promotion_bytes: usize,
    pub avg_collection_time_ms: f64,
    pub max_collection_time_ms: u64,
}

impl GenerationStats {
    pub fn new(generation: Generation) -> Self {
        Self {
            generation,
            ..Default::default()
        }
    }

    pub fn record_collection(&mut self, stats: &CollectionStats) {
        self.collections += 1;
        self.objects_allocated += stats.objects_marked;
        self.bytes_freed += stats.bytes_freed;
        let time_ms = stats.duration_ms as f64;
        self.avg_collection_time_ms = (self.avg_collection_time_ms * (self.collections - 1) as f64 + time_ms) / self.collections as f64;
        if stats.duration_ms > self.max_collection_time_ms {
            self.max_collection_time_ms = stats.duration_ms;
        }
    }

    pub fn record_promotion(&mut self, count: usize, bytes: usize) {
        self.promotion_count += count;
        self.promotion_bytes += bytes;
    }

    pub fn promotion_rate(&self) -> f64 {
        if self.bytes_allocated == 0 {
            0.0
        } else {
            self.promotion_bytes as f64 / self.bytes_allocated as f64
        }
    }
}

/// Atomic statistics for lock-free reads
pub struct AtomicGcStats {
    minor_collections: AtomicUsize,
    major_collections: AtomicUsize,
    total_objects_allocated: AtomicUsize,
    total_bytes_allocated: AtomicUsize,
    total_bytes_freed: AtomicUsize,
    current_heap_size: AtomicUsize,
    peak_heap_size: AtomicUsize,
    last_collection_time_ms: AtomicU64,
    last_collection_objects_freed: AtomicUsize,
}

impl AtomicGcStats {
    pub fn new() -> Self {
        Self {
            minor_collections: AtomicUsize::new(0),
            major_collections: AtomicUsize::new(0),
            total_objects_allocated: AtomicUsize::new(0),
            total_bytes_allocated: AtomicUsize::new(0),
            total_bytes_freed: AtomicUsize::new(0),
            current_heap_size: AtomicUsize::new(0),
            peak_heap_size: AtomicUsize::new(0),
            last_collection_time_ms: AtomicU64::new(0),
            last_collection_objects_freed: AtomicUsize::new(0),
        }
    }

    pub fn record_minor_collection(&self, objects_freed: usize, duration_ms: u64) {
        self.minor_collections.fetch_add(1, Ordering::Relaxed);
        self.total_bytes_freed.fetch_add(objects_freed * 64, Ordering::Relaxed); // Estimate
        self.last_collection_time_ms.store(duration_ms, Ordering::Relaxed);
        self.last_collection_objects_freed.store(objects_freed, Ordering::Relaxed);
    }

    pub fn record_major_collection(&self, objects_freed: usize, duration_ms: u64) {
        self.major_collections.fetch_add(1, Ordering::Relaxed);
        self.total_bytes_freed.fetch_add(objects_freed * 64, Ordering::Relaxed); // Estimate
        self.last_collection_time_ms.store(duration_ms, Ordering::Relaxed);
        self.last_collection_objects_freed.store(objects_freed, Ordering::Relaxed);
    }

    pub fn record_allocation(&self, size: usize) {
        self.total_objects_allocated.fetch_add(1, Ordering::Relaxed);
        self.total_bytes_allocated.fetch_add(size, Ordering::Relaxed);
        let new_size = self.current_heap_size.fetch_add(size, Ordering::Relaxed) + size;
        let mut peak = self.peak_heap_size.load(Ordering::Relaxed);
        while new_size > peak {
            match self.peak_heap_size.compare_exchange_weak(peak, new_size, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => peak = actual,
            }
        }
    }

    pub fn record_deallocation(&self, size: usize) {
        self.current_heap_size.fetch_sub(size, Ordering::Relaxed);
    }

    pub fn minor_collections(&self) -> usize {
        self.minor_collections.load(Ordering::Relaxed)
    }

    pub fn major_collections(&self) -> usize {
        self.major_collections.load(Ordering::Relaxed)
    }

    pub fn total_objects_allocated(&self) -> usize {
        self.total_objects_allocated.load(Ordering::Relaxed)
    }

    pub fn total_bytes_allocated(&self) -> usize {
        self.total_bytes_allocated.load(Ordering::Relaxed)
    }

    pub fn total_bytes_freed(&self) -> usize {
        self.total_bytes_freed.load(Ordering::Relaxed)
    }

    pub fn current_heap_size(&self) -> usize {
        self.current_heap_size.load(Ordering::Relaxed)
    }

    pub fn peak_heap_size(&self) -> usize {
        self.peak_heap_size.load(Ordering::Relaxed)
    }

    pub fn last_collection_time_ms(&self) -> u64 {
        self.last_collection_time_ms.load(Ordering::Relaxed)
    }

    pub fn last_collection_objects_freed(&self) -> usize {
        self.last_collection_objects_freed.load(Ordering::Relaxed)
    }

    pub fn to_gc_stats(&self) -> GcStats {
        GcStats {
            minor_collections: self.minor_collections(),
            major_collections: self.major_collections(),
            total_collections: self.minor_collections() + self.major_collections(),
            total_objects_allocated: self.total_objects_allocated(),
            total_bytes_allocated: self.total_bytes_allocated(),
            total_bytes_freed: self.total_bytes_freed(),
            current_heap_size: self.current_heap_size(),
            peak_heap_size: self.peak_heap_size(),
            last_collection: None, // Would need more detailed tracking
            promotion_rate: 0.0,
            fragmentation: 0.0,
            allocation_rate: 0.0,
            collection_overhead: 0.0,
        }
    }
}

impl Default for AtomicGcStats {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gc_stats() {
        let stats = GcStats::default();
        assert_eq!(stats.minor_collections, 0);
        assert_eq!(stats.heap_utilization(), 0.0);
    }

    #[test]
    fn test_generation_stats() {
        let mut gen_stats = GenerationStats::new(Generation::Young);
        gen_stats.record_collection(&CollectionStats {
            objects_scanned: 100,
            objects_marked: 80,
            objects_copied: 10,
            objects_freed: 20,
            bytes_freed: 2048,
            duration_ms: 5,
            generation: Generation::Young,
        });
        assert_eq!(gen_stats.collections, 1);
        assert_eq!(gen_stats.avg_collection_time_ms, 5.0);
    }

    #[test]
    fn test_atomic_gc_stats() {
        let stats = AtomicGcStats::new();
        stats.record_allocation(1024);
        stats.record_allocation(2048);
        assert_eq!(stats.total_objects_allocated(), 2);
        assert_eq!(stats.total_bytes_allocated(), 3072);
        assert_eq!(stats.current_heap_size(), 3072);

        stats.record_deallocation(1024);
        assert_eq!(stats.current_heap_size(), 2048);

        stats.record_minor_collection(10, 5);
        assert_eq!(stats.minor_collections(), 1);
    }
}
