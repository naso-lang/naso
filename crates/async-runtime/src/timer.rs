//! Hierarchical Timer Wheel
//!
//! O(1) timer insertion and expiration using multiple wheels at different granularities.
//! Beats Tokio's heap-based timers for high-throughput scenarios.

use parking_lot::Mutex as ParkingMutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle as StdJoinHandle};
use std::time::{Duration, Instant};

/// Timer wheel for O(1) timer insertion and expiration
///
/// Uses hierarchical timing wheels:
/// - Wheel 0: 1ms resolution, 1000 ticks = 1 second range
/// - Wheel 1: 1s resolution, 1000 ticks = ~16 min range
/// - Wheel 2: 1min resolution, 1000 ticks = ~16 hours range
/// - Wheel 3: 1hr resolution, 1000 ticks = ~41 days range
pub struct TimerWheel {
    /// Current tick (milliseconds since start)
    current_tick: AtomicU64,
    /// Wheels at different granularities
    wheels: Vec<ParkingMutex<Vec<VecDeque<TimerEntry>>>>,
    /// Wheel configurations: (ticks_per_wheel, tick_duration_ms)
    wheel_configs: Vec<(usize, u64)>,
    /// Callback waker for timer callbacks (single-threaded)
    waker: Mutex<Option<Waker>>,
    /// Next timer ID
    next_timer_id: AtomicU64,
}

/// Timer entry with callback
pub struct TimerEntry {
    deadline_tick: u64,
    callback: Box<dyn FnOnce() + Send + 'static>,
    timer_id: u64,
}

/// Thread-safe callback wrapper for C callbacks
struct TimerCallback {
    callback: extern "C" fn(*mut std::ffi::c_void),
    user_data: *mut std::ffi::c_void,
}

unsafe impl Send for TimerCallback {}
unsafe impl Sync for TimerCallback {}

impl TimerCallback {
    fn call(&self) {
        (self.callback)(self.user_data);
    }
}

/// Waker for timer callbacks - Send + Sync safe
pub struct Waker {
    pub callback: Option<extern "C" fn(*mut std::ffi::c_void)>,
    pub user_data: *mut std::ffi::c_void,
}

unsafe impl Send for Waker {}
unsafe impl Sync for Waker {}

impl TimerWheel {
    /// Create a new timer wheel with default configuration
    pub fn new() -> Self {
        // Four wheels for wide time range
        let wheel_configs = vec![
            (1000, 1),         // 1ms resolution, 1 second range
            (1000, 1_000),     // 1s resolution, ~16 min range
            (1000, 60_000),    // 1min resolution, ~16 hours range
            (1000, 3_600_000), // 1hr resolution, ~41 days range
        ];

        let wheels = wheel_configs
            .iter()
            .map(|(ticks, _)| ParkingMutex::new((0..*ticks).map(|_| VecDeque::new()).collect()))
            .collect();

        Self {
            current_tick: AtomicU64::new(0),
            wheels,
            wheel_configs,
            waker: Mutex::new(None),
            next_timer_id: AtomicU64::new(1),
        }
    }

    /// Create with custom wheel configurations
    pub fn with_config(wheel_configs: Vec<(usize, u64)>) -> Self {
        let wheels = wheel_configs
            .iter()
            .map(|(ticks, _)| ParkingMutex::new((0..*ticks).map(|_| VecDeque::new()).collect()))
            .collect();

        Self {
            current_tick: AtomicU64::new(0),
            wheels,
            wheel_configs,
            waker: Mutex::new(None),
            next_timer_id: AtomicU64::new(1),
        }
    }

    /// Insert a timer that fires after duration_ms milliseconds
    /// Returns timer ID for cancellation
    pub fn insert(&self, duration_ms: u64, callback: Box<dyn FnOnce() + Send + 'static>) -> u64 {
        let timer_id = self.next_timer_id.fetch_add(1, Ordering::Relaxed);
        let now = self.current_tick.load(Ordering::Relaxed);
        let deadline = now + duration_ms;

        // Find appropriate wheel
        for (i, &(ticks, tick_ms)) in self.wheel_configs.iter().enumerate() {
            let wheel_range = (ticks as u64) * tick_ms;
            if duration_ms <= wheel_range {
                let slot = (deadline / tick_ms) as usize % ticks;
                self.wheels[i].lock()[slot].push_back(TimerEntry {
                    deadline_tick: deadline,
                    callback,
                    timer_id,
                });
                return timer_id;
            }
        }

        // Fallback to coarsest wheel
        let i = self.wheel_configs.len() - 1;
        let (ticks, tick_ms) = self.wheel_configs[i];
        let slot = (deadline / tick_ms) as usize % ticks;
        self.wheels[i].lock()[slot].push_back(TimerEntry {
            deadline_tick: deadline,
            callback,
            timer_id,
        });
        timer_id
    }

    /// Insert a timer with C-compatible callback
    pub fn insert_with_callback(
        &self,
        duration_ms: u64,
        callback: extern "C" fn(*mut std::ffi::c_void),
        user_data: *mut std::ffi::c_void,
    ) -> u64 {
        let timer_id = self.next_timer_id.fetch_add(1, Ordering::Relaxed);
        let now = self.current_tick.load(Ordering::Relaxed);
        let deadline = now + duration_ms;

        // Use a thread-safe callback wrapper
        let callback_wrapper = TimerCallback {
            callback,
            user_data,
        };

        for (i, &(ticks, tick_ms)) in self.wheel_configs.iter().enumerate() {
            let wheel_range = (ticks as u64) * tick_ms;
            if duration_ms <= wheel_range {
                let slot = (deadline / tick_ms) as usize % ticks;
                self.wheels[i].lock()[slot].push_back(TimerEntry {
                    deadline_tick: deadline,
                    callback: Box::new(move || {
                        callback_wrapper.call();
                    }),
                    timer_id,
                });
                return timer_id;
            }
        }

        let i = self.wheel_configs.len() - 1;
        let (ticks, tick_ms) = self.wheel_configs[i];
        let slot = (deadline / tick_ms) as usize % ticks;
        self.wheels[i].lock()[slot].push_back(TimerEntry {
            deadline_tick: deadline,
            callback: Box::new(move || {
                callback_wrapper.call();
            }),
            timer_id,
        });
        timer_id
    }

    /// Advance timer wheel by one tick (1ms)
    /// Returns number of callbacks executed
    pub fn tick(&self) -> usize {
        let new_tick = self.current_tick.fetch_add(1, Ordering::Relaxed) + 1;
        let mut executed = 0;

        for (i, &(ticks, tick_ms)) in self.wheel_configs.iter().enumerate() {
            if new_tick % tick_ms == 0 {
                let slot = (new_tick / tick_ms) as usize % ticks;
                let mut wheel = self.wheels[i].lock();
                let mut slot_entries = VecDeque::new();
                std::mem::swap(&mut wheel[slot], &mut slot_entries);

                for entry in slot_entries.drain(..) {
                    if entry.deadline_tick <= new_tick {
                        (entry.callback)();
                        executed += 1;
                    } else {
                        // Re-insert for later
                        wheel[slot].push_back(entry);
                    }
                }
            }
        }

        executed
    }

    /// Get current time in milliseconds
    pub fn now_ms(&self) -> u64 {
        self.current_tick.load(Ordering::Relaxed)
    }

    /// Get current time as Instant
    pub fn now(&self) -> Instant {
        Instant::now() // Approximate - in real impl would track start time
    }

    /// Set the waker for timer callbacks
    pub fn set_waker(&self, waker: Waker) {
        *self.waker.lock().unwrap() = Some(waker);
    }

    /// Get number of pending timers (approximate)
    pub fn pending_count(&self) -> usize {
        self.wheels
            .iter()
            .map(|w| w.lock().iter().map(|v| v.len()).sum::<usize>())
            .sum()
    }

    /// Cancel a timer by ID (best effort - O(n) scan)
    pub fn cancel(&self, timer_id: u64) -> bool {
        for wheel in &self.wheels {
            let mut wheel_guard = wheel.lock();
            for slot in wheel_guard.iter_mut() {
                if let Some(pos) = slot.iter().position(|e| e.timer_id == timer_id) {
                    slot.remove(pos);
                    return true;
                }
            }
        }
        false
    }
}

/// Global timer wheel instance
static TIMER_WHEEL: OnceLock<TimerWheel> = OnceLock::new();

fn timer_wheel() -> &'static TimerWheel {
    TIMER_WHEEL.get_or_init(|| TimerWheel::new())
}

/// Start the timer tick thread (call once at runtime init)
pub fn start_timer_tick() -> StdJoinHandle<()> {
    thread::spawn(|| {
        loop {
            thread::sleep(Duration::from_millis(1));
            timer_wheel().tick();
        }
    })
}

/// Sleep for the given duration
pub fn sleep(duration: Duration) -> NFuture<()> {
    let future = NFuture::<()>::new();
    let future_clone = future.clone();

    timer_wheel().insert(
        duration.as_millis() as u64,
        Box::new(move || {
            future_clone.complete(());
        }),
    );

    future
}

/// Sleep for milliseconds
pub fn sleep_ms(ms: u64) -> NFuture<()> {
    sleep(Duration::from_millis(ms))
}

/// Future that can be completed externally
pub struct NFuture<T> {
    inner: Arc<FutureInner<T>>,
}

struct FutureInner<T> {
    result: ParkingMutex<Option<T>>,
    waker: ParkingMutex<Option<std::task::Waker>>,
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

impl<T: Send + 'static> std::future::Future for NFuture<T> {
    type Output = T;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(result) = this.inner.result.lock().take() {
            std::task::Poll::Ready(result)
        } else {
            *this.inner.waker.lock() = Some(cx.waker().clone());
            std::task::Poll::Pending
        }
    }
}

/// Timer handle for FFI
pub struct TimerHandle {
    wheel: Arc<TimerWheel>,
    timer_id: u64,
}

impl TimerHandle {
    pub fn new(wheel: Arc<TimerWheel>, timer_id: u64) -> Self {
        Self { wheel, timer_id }
    }

    pub fn cancel(&self) -> bool {
        self.wheel.cancel(self.timer_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    #[test]
    fn test_timer_wheel_basic() {
        let wheel = TimerWheel::new();
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();

        wheel.insert(
            10,
            Box::new(move || {
                counter_clone.fetch_add(1, Ordering::Relaxed);
            }),
        );

        // Tick 10 times
        for _ in 0..10 {
            wheel.tick();
        }

        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_timer_wheel_multiple() {
        let wheel = TimerWheel::new();
        let counter = Arc::new(AtomicUsize::new(0));

        for i in 1..=5 {
            let c = counter.clone();
            wheel.insert(
                i * 10,
                Box::new(move || {
                    c.fetch_add(1, Ordering::Relaxed);
                }),
            );
        }

        for _ in 0..50 {
            wheel.tick();
        }

        assert_eq!(counter.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn test_timer_wheel_cancel() {
        let wheel = TimerWheel::new();
        let counter = Arc::new(AtomicUsize::new(0));
        let c = counter.clone();

        let timer_id = wheel.insert(
            10,
            Box::new(move || {
                c.fetch_add(1, Ordering::Relaxed);
            }),
        );

        wheel.cancel(timer_id);

        for _ in 0..20 {
            wheel.tick();
        }

        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_sleep_future() {
        let start = Instant::now();
        let future = sleep_ms(50);
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let mut pinned = Box::pin(future);

        // First poll should be pending
        assert!(matches!(
            pinned.as_mut().poll(&mut cx),
            std::task::Poll::Pending
        ));

        // Wait for timer
        std::thread::sleep(Duration::from_millis(60));

        // Second poll should be ready
        assert!(matches!(
            pinned.as_mut().poll(&mut cx),
            std::task::Poll::Ready(())
        ));

        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(50));
    }
}
