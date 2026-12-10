//! Blocking Thread Pool
//!
//! Dedicated thread pool for CPU-bound blocking operations.
//! Prevents blocking tasks from stalling async workers.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle as StdJoinHandle};
use std::time::Duration;

use crossbeam::channel::{self, Receiver, TryRecvError};
use parking_lot::Mutex as ParkingMutex;

use crate::task::NJoinHandle;

/// Configuration for the blocking pool
#[derive(Debug, Clone)]
pub struct BlockingPoolConfig {
    pub min_threads: usize,
    pub max_threads: usize,
    pub keep_alive: Duration,
    pub stack_size: usize,
}

impl Default for BlockingPoolConfig {
    fn default() -> Self {
        Self {
            min_threads: 0,
            max_threads: 512,
            keep_alive: Duration::from_secs(60),
            stack_size: 2 * 1024 * 1024, // 2MB
        }
    }
}

/// Blocking task
struct BlockingTask {
    id: usize,
    future: Pin<Box<dyn Future<Output = ()> + Send>>,
}

/// Blocking thread pool
pub struct BlockingPool {
    config: BlockingPoolConfig,
    workers: Vec<BlockingWorker>,
    global_queue: Arc<ParkingMutex<VecDeque<BlockingTask>>>,
    shutdown: AtomicBool,
    active_count: AtomicUsize,
    total_spawned: AtomicU64,
    total_completed: AtomicU64,
    condvar: Condvar,
    mutex: Mutex<()>,
}

struct BlockingWorker {
    id: usize,
    handle: Option<StdJoinHandle<()>>,
    pool: Arc<BlockingPoolInner>,
}

struct BlockingPoolInner {
    config: BlockingPoolConfig,
    global_queue: Arc<ParkingMutex<VecDeque<BlockingTask>>>,
    shutdown: AtomicBool,
    condvar: Condvar,
    mutex: Mutex<()>,
    active_count: AtomicUsize,
    next_task_id: AtomicUsize,
}

impl BlockingPool {
    /// Create a new blocking pool
    pub fn new(max_threads: usize) -> Self {
        let config = BlockingPoolConfig {
            max_threads,
            ..Default::default()
        };
        Self::with_config(config)
    }

    /// Create with custom config
    pub fn with_config(config: BlockingPoolConfig) -> Self {
        let inner = Arc::new(BlockingPoolInner {
            config: config.clone(),
            global_queue: Arc::new(ParkingMutex::new(VecDeque::new())),
            shutdown: AtomicBool::new(false),
            condvar: Condvar::new(),
            mutex: Mutex::new(()),
            active_count: AtomicUsize::new(0),
            next_task_id: AtomicUsize::new(1),
        });

        let mut workers = Vec::with_capacity(config.min_threads);
        for i in 0..config.min_threads {
            let pool = inner.clone();
            let handle = thread::Builder::new()
                .name(format!("naso-blocking-{}", i))
                .stack_size(config.stack_size)
                .spawn(move || {
                    Self::worker_loop(i, pool);
                })
                .unwrap();
            workers.push(BlockingWorker {
                id: i,
                handle: Some(handle),
                pool: inner.clone(),
            });
        }

        Self {
            config,
            workers,
            global_queue: inner.global_queue.clone(),
            shutdown: AtomicBool::new(false),
            active_count: AtomicUsize::new(0),
            total_spawned: AtomicU64::new(0),
            total_completed: AtomicU64::new(0),
            condvar: Condvar::new(),
            mutex: Mutex::new(()),
        }
    }

    /// Spawn a blocking task
    pub fn spawn<F, R>(&self, f: F) -> NJoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let (tx, rx) = channel::bounded(1);
        let task_id = self.total_spawned.fetch_add(1, Ordering::Relaxed) as usize;

        let task = BlockingTask {
            id: task_id,
            future: Box::pin(async move {
                let result = f();
                let _ = tx.send(result);
            }),
        };

        self.global_queue.lock().push_back(task);
        self.condvar.notify_one();

        NJoinHandle { receiver: rx }
    }

    /// Worker loop
    fn worker_loop(worker_id: usize, pool: Arc<BlockingPoolInner>) {
        loop {
            if pool.shutdown.load(Ordering::Relaxed) {
                break;
            }

            // Try global queue
            let task = {
                let mut global = pool.global_queue.lock();
                global.pop_front()
            };

            if let Some(mut task) = task {
                pool.active_count.fetch_add(1, Ordering::Relaxed);
                let waker = futures::task::noop_waker();
                let mut cx = Context::from_waker(&waker);
                let _ = task.future.as_mut().poll(&mut cx);
                pool.active_count.fetch_sub(1, Ordering::Relaxed);
            } else {
                // Wait for work
                let mut guard = pool.mutex.lock().unwrap();
                while pool.global_queue.lock().is_empty() && !pool.shutdown.load(Ordering::Relaxed)
                {
                    guard = pool.condvar.wait(guard).unwrap();
                }
            }
        }
    }

    /// Get queue depth
    pub fn queue_depth(&self) -> usize {
        self.global_queue.lock().len()
    }

    /// Get active thread count
    pub fn active_count(&self) -> usize {
        self.active_count.load(Ordering::Relaxed)
    }

    /// Get total spawned
    pub fn total_spawned(&self) -> u64 {
        self.total_spawned.load(Ordering::Relaxed)
    }

    /// Get total completed
    pub fn total_completed(&self) -> u64 {
        self.total_completed.load(Ordering::Relaxed)
    }

    /// Shutdown the pool
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.condvar.notify_all();
        // In real impl, would join all workers
    }
}

/// Future for blocking operations
pub struct BlockingFuture<T> {
    inner: Arc<BlockingFutureInner<T>>,
}

struct BlockingFutureInner<T> {
    result: ParkingMutex<Option<T>>,
    waker: ParkingMutex<Option<Waker>>,
}

impl<T> BlockingFuture<T> {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(BlockingFutureInner {
                result: ParkingMutex::new(None),
                waker: ParkingMutex::new(None),
            }),
        }
    }

    pub fn complete(&self, value: T) {
        *self.inner.result.lock() = Some(value);
        if let Some(waker) = self.inner.waker.lock().take() {
            waker.wake();
        }
    }
}

impl<T> Clone for BlockingFuture<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T: Send + 'static> Future for BlockingFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(result) = this.inner.result.lock().take() {
            Poll::Ready(result)
        } else {
            *this.inner.waker.lock() = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

/// Spawn a blocking operation as a future
pub fn spawn_blocking_future<F, R>(f: F) -> BlockingFuture<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let future = BlockingFuture::new();
    let future_clone = future.clone();

    thread::spawn(move || {
        let result = f();
        future_clone.complete(result);
    });

    future
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn test_blocking_pool_creation() {
        let pool = BlockingPool::new(4);
        assert_eq!(pool.config.max_threads, 4);
        pool.shutdown();
    }

    #[test]
    fn test_blocking_pool_spawn() {
        let pool = BlockingPool::new(2);
        let counter = Arc::new(AtomicUsize::new(0));
        let c = counter.clone();

        let handle = pool.spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            c.fetch_add(1, Ordering::Relaxed);
            42
        });

        let result = handle.join().unwrap();
        assert_eq!(result, 42);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        pool.shutdown();
    }

    #[test]
    fn test_blocking_pool_multiple() {
        let pool = BlockingPool::new(4);
        let counter = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..10 {
            let c = counter.clone();
            handles.push(pool.spawn(move || {
                std::thread::sleep(Duration::from_millis(5));
                c.fetch_add(1, Ordering::Relaxed);
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(counter.load(Ordering::Relaxed), 10);
        pool.shutdown();
    }

    #[test]
    fn test_blocking_future() {
        let future = spawn_blocking_future(|| {
            std::thread::sleep(Duration::from_millis(10));
            42
        });

        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut pinned = Box::pin(future);

        // First poll should be pending
        assert!(matches!(pinned.as_mut().poll(&mut cx), Poll::Pending));

        // Wait for completion
        std::thread::sleep(Duration::from_millis(20));

        // Second poll should be ready
        assert!(matches!(pinned.as_mut().poll(&mut cx), Poll::Ready(42)));
    }
}
