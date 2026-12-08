//! GC runtime configuration and handle

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use parking_lot::Mutex;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use crate::object::GcHeader;
use crate::gc::{Gc, GcWeak};
use crate::collector::Collector;
use crate::write_barrier::WriteBarrier;
use crate::finalizer::FinalizerQueue;
use crate::{GcError, GcObject, GcStats, ObjectId, Result};

/// Configuration for the GC runtime
#[derive(Debug, Clone)]
pub struct GcConfig {
    /// Nursery size in bytes
    pub nursery_size: usize,
    /// Old generation initial size in bytes
    pub old_gen_size: usize,
    /// Maximum heap size in bytes (0 = unlimited)
    pub max_heap_size: usize,
    /// Target allocation rate before triggering minor GC (bytes/sec)
    pub minor_gc_threshold: usize,
    /// Target old gen utilization before triggering major GC (0.0-1.0)
    pub major_gc_threshold: f64,
    /// Enable incremental collection
    pub incremental: bool,
    /// Enable concurrent collection
    pub concurrent: bool,
    /// Number of collector threads (0 = auto)
    pub collector_threads: usize,
    /// Collection interval for automatic collections (ms)
    pub auto_collect_interval_ms: u64,
    /// Enable write barriers
    pub write_barriers: bool,
    /// Enable finalizers
    pub finalizers: bool,
}

impl Default for GcConfig {
    fn default() -> Self {
        Self {
            nursery_size: 16 * 1024 * 1024,      // 16MB
            old_gen_size: 64 * 1024 * 1024,       // 64MB
            max_heap_size: 0,                      // Unlimited
            minor_gc_threshold: 100 * 1024 * 1024, // 100MB/s
            major_gc_threshold: 0.8,               // 80%
            incremental: true,
            concurrent: false,
            collector_threads: 0,
            auto_collect_interval_ms: 1000,
            write_barriers: true,
            finalizers: true,
        }
    }
}

/// Handle to the GC runtime for allocation and collection
pub struct GcRuntime {
    config: GcConfig,
    collector: Arc<Collector>,
    write_barrier: Option<Arc<WriteBarrier>>,
    finalizer_queue: Option<Arc<FinalizerQueue>>,
    running: AtomicBool,
    stats: Arc<Mutex<GcStats>>,
    allocator_thread: Option<thread::JoinHandle<()>>,
}

impl GcRuntime {
    /// Create a new GC runtime
    pub fn new(config: GcConfig) -> Result<Self> {
        let collector = Arc::new(Collector::new(&config)?);
        let write_barrier = if config.write_barriers {
            Some(Arc::new(WriteBarrier::new()))
        } else {
            None
        };
        let finalizer_queue = if config.finalizers {
            Some(Arc::new(FinalizerQueue::new()))
        } else {
            None
        };

        let runtime = Self {
            config,
            collector,
            write_barrier,
            finalizer_queue,
            running: AtomicBool::new(false),
            stats: Arc::new(Mutex::new(GcStats::default())),
            allocator_thread: None,
        };

        Ok(runtime)
    }

    /// Get a handle for allocation from this runtime
    pub fn handle(&self) -> GcHandle {
        GcHandle {
            collector: self.collector.clone(),
            write_barrier: self.write_barrier.clone(),
            finalizer_queue: self.finalizer_queue.clone(),
            stats: self.stats.clone(),
        }
    }

    /// Allocate a GC-managed object
    pub fn allocate<T: GcObject + 'static>(&self, obj: T) -> Result<Gc<T>> {
        self.handle().allocate(obj)
    }

    /// Trigger a minor collection
    pub fn collect_minor(&self) -> Result<crate::collector::CollectionStats> {
        self.collector.collect_minor()
    }

    /// Trigger a major collection
    pub fn collect_major(&self) -> Result<crate::collector::CollectionStats> {
        self.collector.collect_major()
    }

    /// Trigger a full collection
    pub fn collect(&self) -> Result<crate::collector::CollectionStats> {
        self.collector.collect_full()
    }

    /// Get current GC statistics
    pub fn stats(&self) -> GcStats {
        *self.stats.lock()
    }

    /// Start automatic background collection
    pub fn start_auto_collect(&mut self) {
        if self.running.swap(true, Ordering::AcqRel) {
            return; // Already running
        }

        let collector = self.collector.clone();
        let interval = Duration::from_millis(self.config.auto_collect_interval_ms);
        let running = Arc::new(AtomicBool::new(true));
        let running_clone = running.clone();

        let handle = thread::spawn(move || {
            while running_clone.load(Ordering::Relaxed) {
                thread::sleep(interval);
                if !running_clone.load(Ordering::Relaxed) {
                    break;
                }
                // Try minor collection
                let _ = collector.collect_minor();
            }
        });

        self.allocator_thread = Some(handle);
    }

    /// Stop automatic background collection
    pub fn stop_auto_collect(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.allocator_thread.take() {
            let _ = handle.join();
        }
    }

    /// Shutdown the GC runtime
    pub fn shutdown(mut self) -> Result<()> {
        self.stop_auto_collect();
        self.collector.shutdown()?;
        Ok(())
    }
}

impl Drop for GcRuntime {
    fn drop(&mut self) {
        self.stop_auto_collect();
    }
}

/// Handle for allocating GC objects
pub struct GcHandle {
    collector: Arc<Collector>,
    write_barrier: Option<Arc<WriteBarrier>>,
    finalizer_queue: Option<Arc<FinalizerQueue>>,
    stats: Arc<Mutex<GcStats>>,
}

impl GcHandle {
    /// Allocate a new GC object
    pub fn allocate<T: GcObject + 'static>(&self, mut obj: T) -> Result<Gc<T>> {
        let id = ObjectId::new();
        let size = obj.size();
        obj.header_mut().id = id;
        obj.header_mut().generation = crate::Generation::Young;

        let gc_obj = self.collector.allocate_young(obj)?;

        if let Some(ref wb) = self.write_barrier {
            wb.register_object(gc_obj.id());
        }

        Ok(gc_obj)
    }

    /// Allocate a large object directly in old generation
    pub fn allocate_large<T: GcObject + 'static>(&self, mut obj: T) -> Result<Gc<T>> {
        let id = ObjectId::new();
        obj.header_mut().id = id;
        obj.header_mut().generation = crate::Generation::Old;
        obj.header_mut().set_large(true);

        let gc_obj = self.collector.allocate_old(obj)?;

        if let Some(ref wb) = self.write_barrier {
            wb.register_object(gc_obj.id());
        }

        Ok(gc_obj)
    }

    /// Register a write barrier for a field update
    pub fn write_barrier(&self, obj_id: ObjectId, field_offset: usize) {
        if let Some(ref wb) = self.write_barrier {
            wb.record_write(obj_id, field_offset);
        }
    }

    /// Get a weak reference to an object
    pub fn downgrade<T: GcObject + 'static>(&self, gc: &Gc<T>) -> GcWeak<T> {
        gc.downgrade()
    }

    /// Trigger minor collection
    pub fn collect_minor(&self) -> Result<crate::collector::CollectionStats> {
        self.collector.collect_minor()
    }

    /// Trigger major collection
    pub fn collect_major(&self) -> Result<crate::collector::CollectionStats> {
        self.collector.collect_major()
    }

    /// Trigger full collection
    pub fn collect(&self) -> Result<crate::collector::CollectionStats> {
        self.collector.collect_full()
    }

    /// Get current statistics
    pub fn stats(&self) -> GcStats {
        *self.stats.lock()
    }
}

impl Clone for GcHandle {
    fn clone(&self) -> Self {
        Self {
            collector: self.collector.clone(),
            write_barrier: self.write_barrier.clone(),
            finalizer_queue: self.finalizer_queue.clone(),
            stats: self.stats.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gc_config_default() {
        let config = GcConfig::default();
        assert_eq!(config.nursery_size, 16 * 1024 * 1024);
        assert_eq!(config.old_gen_size, 64 * 1024 * 1024);
        assert!(config.incremental);
        assert!(config.write_barriers);
        assert!(config.finalizers);
    }

    #[test]
    fn test_gc_runtime_creation() {
        let config = GcConfig::default();
        let runtime = GcRuntime::new(config).unwrap();
        let handle = runtime.handle();
        let _stats = handle.stats();
    }
}
