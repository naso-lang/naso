//! Task System for Naso Async Runtime
//!
//! Provides task creation, execution, joining, and cancellation.

use crossbeam::channel::{self, Receiver, Sender, TryRecvError};
use parking_lot::Mutex as ParkingMutex;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::thread::JoinHandle as StdJoinHandle;

/// Unique task ID generator
static TASK_ID_COUNTER: AtomicUsize = AtomicUsize::new(1);

/// Task identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskId(pub usize);

impl TaskId {
    fn new() -> Self {
        TaskId(TASK_ID_COUNTER.fetch_add(1, Ordering::Relaxed))
    }
}

/// Task state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Runnable,
    Running,
    Blocked,
    Completed,
    Cancelled,
}

/// A task that can be executed by the runtime
pub struct Task {
    id: TaskId,
    future: ParkingMutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>,
    state: ParkingMutex<TaskState>,
    pub waker: ParkingMutex<Option<Waker>>,
    join_sender: Option<Sender<()>>,
    join_receiver: Option<Receiver<()>>,
    cancel_flag: Arc<AtomicBool>,
    /// Metrics
    created_at: std::time::Instant,
    poll_count: AtomicUsize,
}

impl Task {
    /// Create a new task from a future
    pub fn new<F>(future: F) -> (Self, Receiver<()>)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let (join_tx, join_rx) = channel::bounded(1);
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let task = Task {
            id: TaskId::new(),
            future: ParkingMutex::new(Some(Box::pin(future))),
            state: ParkingMutex::new(TaskState::Runnable),
            waker: ParkingMutex::new(None),
            join_sender: Some(join_tx),
            join_receiver: None,
            cancel_flag,
            created_at: std::time::Instant::now(),
            poll_count: AtomicUsize::new(0),
        };

        (task, join_rx)
    }

    /// Poll the task
    pub fn poll(&self, cx: &mut Context<'_>) -> Poll<()> {
        self.poll_count.fetch_add(1, Ordering::Relaxed);
        *self.state.lock() = TaskState::Running;
        *self.waker.lock() = Some(cx.waker().clone());

        let mut future_guard = self.future.lock();
        let result = future_guard.as_mut().map(|f| f.as_mut().poll(cx));

        match result {
            Some(Poll::Ready(())) => {
                *self.state.lock() = TaskState::Completed;
                *future_guard = None;
                if let Some(tx) = &self.join_sender {
                    let _ = tx.send(());
                }
                Poll::Ready(())
            }
            Some(Poll::Pending) => {
                *self.state.lock() = TaskState::Runnable;
                Poll::Pending
            }
            None => Poll::Ready(()),
        }
    }

    /// Cancel the task
    pub fn cancel(&self) {
        *self.state.lock() = TaskState::Cancelled;
        self.cancel_flag.store(true, Ordering::Relaxed);
        if let Some(waker) = self.waker.lock().take() {
            waker.wake();
        }
    }

    /// Check if task is completed
    pub fn is_completed(&self) -> bool {
        matches!(
            *self.state.lock(),
            TaskState::Completed | TaskState::Cancelled
        )
    }

    /// Check if task is cancelled
    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::Relaxed)
    }

    /// Get task ID
    pub fn id(&self) -> TaskId {
        self.id
    }

    /// Get task state
    pub fn state(&self) -> TaskState {
        *self.state.lock()
    }

    /// Get poll count
    pub fn poll_count(&self) -> usize {
        self.poll_count.load(Ordering::Relaxed)
    }

    /// Get elapsed time since creation
    pub fn elapsed(&self) -> std::time::Duration {
        self.created_at.elapsed()
    }
}

/// Join handle for waiting on task completion
pub struct JoinHandle {
    pub receiver: Receiver<()>,
}

impl JoinHandle {
    /// Wait for the task to complete
    pub fn join(self) {
        let _ = self.receiver.recv();
    }

    /// Try to join without blocking
    pub fn try_join(&self) -> Result<(), TryRecvError> {
        self.receiver.try_recv()
    }

    /// Check if task is done
    pub fn is_finished(&self) -> bool {
        self.receiver.is_empty()
    }
}

/// Type-erased join handle for FFI
pub struct NJoinHandle<T> {
    pub receiver: Receiver<T>,
}

impl<T: Send + 'static> NJoinHandle<T> {
    pub fn join(self) -> Result<T, Box<dyn std::error::Error + Send + Sync>> {
        self.receiver.recv().map_err(|_| "Task panicked".into())
    }

    pub fn try_join(&self) -> Result<T, TryRecvError> {
        self.receiver.try_recv()
    }
}

/// Spawn a task on the current runtime
pub fn spawn<F>(future: F) -> JoinHandle
where
    F: Future<Output = ()> + Send + 'static,
{
    // This would normally use the global runtime
    // For now, we'll use a simple thread-based approach
    // In real implementation, this would push to the work-stealing queue
    let (task, rx) = Task::new(future);
    let _ = crate::runtime::GLOBAL_RUNTIME.get_or_init(|| {
        let config = crate::runtime::RuntimeConfig::default();
        let runtime = crate::runtime::Runtime::new(config).expect("Failed to create runtime");
        crate::runtime::RuntimeHandle::new(runtime)
    });
    // Push to global queue - simplified for now
    std::thread::spawn(move || {
        let mut task = task;
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        while !task.is_completed() {
            let _ = task.poll(&mut cx);
        }
    });
    JoinHandle { receiver: rx }
}

/// Spawn a blocking task on the dedicated blocking pool
pub fn spawn_blocking<F, R>(f: F) -> NJoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let (tx, rx) = channel::bounded(1);
    std::thread::spawn(move || {
        let result = f();
        let _ = tx.send(result);
    });
    NJoinHandle { receiver: rx }
}

/// Future that can be completed externally
pub struct NFuture<T> {
    inner: Arc<FutureInner<T>>,
}

struct FutureInner<T> {
    result: ParkingMutex<Option<T>>,
    waker: ParkingMutex<Option<Waker>>,
}

impl<T> NFuture<T> {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(FutureInner {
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

    pub fn take_result(&self) -> Option<T> {
        self.inner.result.lock().take()
    }
}

impl<T> Clone for NFuture<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T: Send + 'static> Future for NFuture<T> {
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

/// Wrapper that converts a future with output to a future with output ()
pub struct FutureWrap<F> {
    inner: Pin<Box<F>>,
}

impl<F> FutureWrap<F> {
    pub fn new(f: F) -> Self {
        Self { inner: Box::pin(f) }
    }
}

impl<F: Future<Output = Vec<u8>> + Send + 'static> Future for FutureWrap<F> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = unsafe { self.get_unchecked_mut().inner.as_mut() };
        match inner.poll(cx) {
            Poll::Ready(_) => Poll::Ready(()),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Async channel sender
pub struct NSender<T> {
    inner: Sender<T>,
}

/// Async channel receiver
pub struct NReceiver<T> {
    inner: Receiver<T>,
}

pub fn nchannel<T>(capacity: usize) -> (NSender<T>, NReceiver<T>) {
    let (tx, rx) = if capacity == 0 {
        channel::unbounded()
    } else {
        channel::bounded(capacity)
    };
    (NSender { inner: tx }, NReceiver { inner: rx })
}

impl<T> NSender<T> {
    pub fn send(&self, value: T) -> Result<(), channel::SendError<T>> {
        self.inner.send(value).map_err(|e| e.into())
    }

    pub fn try_send(&self, value: T) -> Result<(), channel::TrySendError<T>> {
        self.inner.try_send(value)
    }
}

impl<T> NReceiver<T> {
    pub fn recv(&self) -> Option<T> {
        self.inner.recv().ok()
    }

    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.inner.try_recv()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_task_creation() {
        let (task, _rx) = Task::new(async {});
        assert_eq!(task.state(), TaskState::Runnable);
        assert!(!task.is_completed());
    }

    #[test]
    fn test_task_poll() {
        let (task, _rx) = Task::new(async {});
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let result = task.poll(&mut cx);
        assert_eq!(result, Poll::Ready(()));
        assert!(task.is_completed());
    }

    #[test]
    fn test_task_cancel() {
        let (task, _rx) = Task::new(async {});
        task.cancel();
        assert!(task.is_cancelled());
        assert_eq!(task.state(), TaskState::Cancelled);
    }

    #[test]
    fn test_nfuture() {
        let future = NFuture::<i32>::new();
        let future_clone = future.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            future_clone.complete(42);
        });
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut pinned = Box::pin(future);
        assert_eq!(pinned.as_mut().poll(&mut cx), Poll::Pending);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(pinned.as_mut().poll(&mut cx), Poll::Ready(42));
    }

    #[test]
    fn test_channel() {
        let (tx, rx) = nchannel::<i32>(10);
        tx.send(42).unwrap();
        assert_eq!(rx.recv(), Some(42));
    }
}
