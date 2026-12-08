//! Finalizer support for GC objects

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use parking_lot::Mutex;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use crate::{ObjectId, GcError, Result};

/// Finalizer function type
pub type FinalizerFn = Box<dyn FnOnce() + Send + 'static>;

/// Finalizer queue for running finalizers
pub struct FinalizerQueue {
    queue: Arc<Mutex<Vec<FinalizerEntry>>>,
    running: Arc<AtomicBool>,
    worker_thread: Mutex<Option<thread::JoinHandle<()>>>,
}

struct FinalizerEntry {
    object_id: ObjectId,
    finalizer: FinalizerFn,
}

impl FinalizerQueue {
    pub fn new() -> Self {
        Self {
            queue: Arc::new(Mutex::new(Vec::new())),
            running: Arc::new(AtomicBool::new(false)),
            worker_thread: Mutex::new(None),
        }
    }

    /// Register a finalizer for an object
    pub fn register(&self, object_id: ObjectId, finalizer: FinalizerFn) {
        let mut queue = self.queue.lock();
        queue.push(FinalizerEntry { object_id, finalizer });
    }

    /// Start the finalizer worker thread
    pub fn start_worker(&self) {
        if self.running.swap(true, Ordering::AcqRel) {
            return; // Already running
        }

        let queue = self.queue.clone();
        let running = self.running.clone();

        let handle = thread::spawn(move || {
            while running.load(Ordering::Relaxed) {
                let finalizer = {
                    let mut q = queue.lock();
                    q.pop()
                };

                if let Some(entry) = finalizer {
                    // Run finalizer
                    (entry.finalizer)();
                } else {
                    // No finalizers, sleep briefly
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });

        *self.worker_thread.lock() = Some(handle);
    }

    /// Stop the finalizer worker thread
    pub fn stop_worker(&self) {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.worker_thread.lock().take() {
            let _ = handle.join();
        }
    }

    /// Run all pending finalizers synchronously
    pub fn run_all(&self) {
        let mut queue = self.queue.lock();
        while let Some(entry) = queue.pop() {
            (entry.finalizer)();
        }
    }

    /// Run finalizers for a specific object
    pub fn run_for_object(&self, object_id: ObjectId) {
        let mut queue = self.queue.lock();
        let mut remaining = Vec::new();
        for entry in queue.drain(..) {
            if entry.object_id == object_id {
                (entry.finalizer)();
            } else {
                remaining.push(entry);
            }
        }
        *queue = remaining;
    }

    pub fn pending_count(&self) -> usize {
        self.queue.lock().len()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

impl Default for FinalizerQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FinalizerQueue {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

/// Finalizer registration helper
pub struct Finalizer {
    queue: Arc<FinalizerQueue>,
}

impl Finalizer {
    pub fn new(queue: Arc<FinalizerQueue>) -> Self {
        Self { queue }
    }

    pub fn register<F>(&self, object_id: ObjectId, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.queue.register(object_id, Box::new(f));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn test_finalizer_queue() {
        let queue = FinalizerQueue::new();
        let counter = Arc::new(AtomicUsize::new(0));
        let c = counter.clone();

        queue.register(ObjectId::new(), Box::new(move || {
            c.fetch_add(1, Ordering::Relaxed);
        }));

        queue.run_all();
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_finalizer_worker() {
        let queue = Arc::new(FinalizerQueue::new());
        let counter = Arc::new(AtomicUsize::new(0));

        for _ in 0..10 {
            let c = counter.clone();
            queue.register(ObjectId::new(), Box::new(move || {
                c.fetch_add(1, Ordering::Relaxed);
            }));
        }

        queue.start_worker();
        std::thread::sleep(std::time::Duration::from_millis(100));
        queue.stop_worker();

        assert_eq!(counter.load(Ordering::Relaxed), 10);
    }
}
