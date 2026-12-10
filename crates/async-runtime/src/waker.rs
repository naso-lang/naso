//! Task Waker Implementation
//!
//! Custom waker for integrating with the work-stealing scheduler.

use std::sync::Arc;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use crate::task::Task;

/// Custom waker that re-queues tasks to the worker's local queue
pub struct TaskWaker {
    task: Arc<Task>,
    worker_id: usize,
}

impl TaskWaker {
    pub fn new(task: Arc<Task>, worker_id: usize) -> Waker {
        let waker = Self { task, worker_id };
        unsafe {
            Waker::from_raw(RawWaker::new(
                Arc::into_raw(Arc::new(waker)) as *const (),
                &VTABLE,
            ))
        }
    }
}

/// Raw waker vtable
static VTABLE: RawWakerVTable =
    RawWakerVTable::new(clone_waker, wake_waker, wake_by_ref_waker, drop_waker);

unsafe fn clone_waker(ptr: *const ()) -> RawWaker {
    let waker = &*(ptr as *const TaskWaker);
    let cloned = Arc::new(TaskWaker {
        task: waker.task.clone(),
        worker_id: waker.worker_id,
    });
    RawWaker::new(Arc::into_raw(cloned) as *const (), &VTABLE)
}

unsafe fn wake_waker(ptr: *const ()) {
    let waker = Arc::from_raw(ptr as *const TaskWaker);
    wake_task(waker);
}

unsafe fn wake_by_ref_waker(ptr: *const ()) {
    let waker = &*(ptr as *const TaskWaker);
    wake_task_ref(waker);
}

unsafe fn drop_waker(ptr: *const ()) {
    let _ = Arc::from_raw(ptr as *const TaskWaker);
}

fn wake_task(waker: Arc<TaskWaker>) {
    // Re-queue the task to the worker's local queue
    // In real implementation, would push to the specific worker's queue
    // For now, just wake the task's waker
    if let Some(w) = waker.task.waker.lock().take() {
        w.wake();
    }
}

fn wake_task_ref(waker: &TaskWaker) {
    if let Some(w) = waker.task.waker.lock().take() {
        w.wake_by_ref();
    }
}

/// Yield control to the scheduler
pub fn yield_now() {
    // In real implementation, this would:
    // 1. Get current task from thread-local storage
    // 2. Re-queue it to the worker's local queue
    // 3. Return Poll::Pending
    // For now, just a no-op that the compiler can optimize
    std::hint::spin_loop();
}

/// Yield future - returns pending once then ready
pub struct YieldNow {
    yielded: bool,
}

impl YieldNow {
    pub fn new() -> Self {
        Self { yielded: false }
    }
}

impl std::future::Future for YieldNow {
    type Output = ();

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.yielded {
            Poll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// Sleep future using timer wheel
pub fn sleep(duration: std::time::Duration) -> crate::timer::NFuture<()> {
    crate::timer::sleep(duration)
}

/// Sleep for milliseconds
pub fn sleep_ms(ms: u64) -> crate::timer::NFuture<()> {
    crate::timer::sleep_ms(ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll;

    #[test]
    fn test_yield_now() {
        let mut yield_now = YieldNow::new();
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        assert_eq!(
            std::pin::Pin::new(&mut yield_now).poll(&mut cx),
            Poll::Pending
        );
        assert_eq!(
            std::pin::Pin::new(&mut yield_now).poll(&mut cx),
            Poll::Ready(())
        );
    }
}
