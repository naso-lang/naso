//! Runtime Metrics
//!
//! Built-in observability for per-task, per-worker, and global metrics.
//! No external dependencies like `tokio-metrics` needed.

use parking_lot::Mutex as ParkingMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Global runtime metrics
#[derive(Debug, Clone, Default)]
pub struct RuntimeMetrics {
    pub total_tasks_spawned: u64,
    pub total_tasks_completed: u64,
    pub total_tasks_stolen: u64,
    pub total_steal_attempts: u64,
    pub active_workers: usize,
    pub global_queue_depth: u64,
    pub blocking_pool_queue_depth: u64,
    pub timer_wheel_ticks: u64,
    pub io_events_processed: u64,
    pub uptime: Duration,
}

/// Per-worker metrics
#[derive(Debug)]
pub struct WorkerMetrics {
    pub worker_id: usize,
    pub tasks_executed: AtomicU64,
    pub tasks_stolen: AtomicU64,
    pub steal_attempts: AtomicU64,
    pub local_queue_depth: AtomicU64,
    pub idle_cycles: AtomicU64,
    pub busy_cycles: AtomicU64,
    pub last_poll_time: Duration,
}

impl WorkerMetrics {
    pub fn new(worker_id: usize) -> Self {
        Self {
            worker_id,
            tasks_executed: AtomicU64::new(0),
            tasks_stolen: AtomicU64::new(0),
            steal_attempts: AtomicU64::new(0),
            local_queue_depth: AtomicU64::new(0),
            idle_cycles: AtomicU64::new(0),
            busy_cycles: AtomicU64::new(0),
            last_poll_time: Duration::ZERO,
        }
    }

    pub fn clone(&self) -> Self {
        Self {
            worker_id: self.worker_id,
            tasks_executed: AtomicU64::new(self.tasks_executed.load(Ordering::Relaxed)),
            tasks_stolen: AtomicU64::new(self.tasks_stolen.load(Ordering::Relaxed)),
            steal_attempts: AtomicU64::new(self.steal_attempts.load(Ordering::Relaxed)),
            local_queue_depth: AtomicU64::new(self.local_queue_depth.load(Ordering::Relaxed)),
            idle_cycles: AtomicU64::new(self.idle_cycles.load(Ordering::Relaxed)),
            busy_cycles: AtomicU64::new(self.busy_cycles.load(Ordering::Relaxed)),
            last_poll_time: self.last_poll_time,
        }
    }

    pub fn snapshot(&self) -> WorkerMetricsSnapshot {
        WorkerMetricsSnapshot {
            worker_id: self.worker_id,
            tasks_executed: self.tasks_executed.load(Ordering::Relaxed),
            tasks_stolen: self.tasks_stolen.load(Ordering::Relaxed),
            steal_attempts: self.steal_attempts.load(Ordering::Relaxed),
            local_queue_depth: self.local_queue_depth.load(Ordering::Relaxed),
            idle_cycles: self.idle_cycles.load(Ordering::Relaxed),
            busy_cycles: self.busy_cycles.load(Ordering::Relaxed),
            last_poll_time: self.last_poll_time,
        }
    }
}

/// Snapshot of worker metrics (Cloneable)
#[derive(Debug, Clone)]
pub struct WorkerMetricsSnapshot {
    pub worker_id: usize,
    pub tasks_executed: u64,
    pub tasks_stolen: u64,
    pub steal_attempts: u64,
    pub local_queue_depth: u64,
    pub idle_cycles: u64,
    pub busy_cycles: u64,
    pub last_poll_time: Duration,
}

/// Per-task metrics
#[derive(Debug)]
pub struct TaskMetrics {
    pub task_id: u64,
    pub poll_count: AtomicU64,
    pub total_poll_time: Mutex<Duration>,
    pub created_at: Instant,
    pub completed_at: Mutex<Option<Instant>>,
    pub stolen_count: AtomicU64,
}

impl TaskMetrics {
    pub fn new(task_id: u64) -> Self {
        Self {
            task_id,
            poll_count: AtomicU64::new(0),
            total_poll_time: Mutex::new(Duration::ZERO),
            created_at: Instant::now(),
            completed_at: Mutex::new(None),
            stolen_count: AtomicU64::new(0),
        }
    }

    pub fn clone(&self) -> Self {
        Self {
            task_id: self.task_id,
            poll_count: AtomicU64::new(self.poll_count.load(Ordering::Relaxed)),
            total_poll_time: Mutex::new(*self.total_poll_time.lock().unwrap()),
            created_at: self.created_at,
            completed_at: Mutex::new(*self.completed_at.lock().unwrap()),
            stolen_count: AtomicU64::new(self.stolen_count.load(Ordering::Relaxed)),
        }
    }

    pub fn record_poll(&self, duration: Duration) {
        self.poll_count.fetch_add(1, Ordering::Relaxed);
        *self.total_poll_time.lock().unwrap() += duration;
    }

    pub fn mark_completed(&self) {
        *self.completed_at.lock().unwrap() = Some(Instant::now());
    }

    pub fn record_steal(&self) {
        self.stolen_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn avg_poll_time(&self) -> Duration {
        let count = self.poll_count.load(Ordering::Relaxed);
        if count == 0 {
            Duration::ZERO
        } else {
            *self.total_poll_time.lock().unwrap() / count as u32
        }
    }

    pub fn total_time(&self) -> Duration {
        self.completed_at
            .lock()
            .unwrap()
            .unwrap_or_else(Instant::now)
            - self.created_at
    }

    pub fn snapshot(&self) -> TaskMetricsSnapshot {
        TaskMetricsSnapshot {
            task_id: self.task_id,
            poll_count: self.poll_count.load(Ordering::Relaxed),
            total_poll_time: *self.total_poll_time.lock().unwrap(),
            created_at: self.created_at,
            completed_at: *self.completed_at.lock().unwrap(),
            stolen_count: self.stolen_count.load(Ordering::Relaxed),
        }
    }
}

/// Snapshot of task metrics (Cloneable)
#[derive(Debug, Clone)]
pub struct TaskMetricsSnapshot {
    pub task_id: u64,
    pub poll_count: u64,
    pub total_poll_time: Duration,
    pub created_at: Instant,
    pub completed_at: Option<Instant>,
    pub stolen_count: u64,
}

/// Metrics collector (internal)
pub struct MetricsCollector {
    start_time: Instant,
    tasks_spawned: AtomicU64,
    tasks_completed: AtomicU64,
    tasks_stolen: AtomicU64,
    steal_attempts: AtomicU64,
    global_queue_depth: AtomicU64,
    blocking_pool_queue_depth: AtomicU64,
    timer_wheel_ticks: AtomicU64,
    io_events_processed: AtomicU64,
    worker_metrics: ParkingMutex<Vec<WorkerMetrics>>,
    task_metrics: ParkingMutex<Vec<TaskMetrics>>,
}

impl MetricsCollector {
    pub fn new() -> Self {
        Self {
            start_time: Instant::now(),
            tasks_spawned: AtomicU64::new(0),
            tasks_completed: AtomicU64::new(0),
            tasks_stolen: AtomicU64::new(0),
            steal_attempts: AtomicU64::new(0),
            global_queue_depth: AtomicU64::new(0),
            blocking_pool_queue_depth: AtomicU64::new(0),
            timer_wheel_ticks: AtomicU64::new(0),
            io_events_processed: AtomicU64::new(0),
            worker_metrics: ParkingMutex::new(Vec::new()),
            task_metrics: ParkingMutex::new(Vec::new()),
        }
    }

    pub fn collect(&self) -> RuntimeMetrics {
        RuntimeMetrics {
            total_tasks_spawned: self.tasks_spawned.load(Ordering::Relaxed),
            total_tasks_completed: self.tasks_completed.load(Ordering::Relaxed),
            total_tasks_stolen: self.tasks_stolen.load(Ordering::Relaxed),
            total_steal_attempts: self.steal_attempts.load(Ordering::Relaxed),
            active_workers: self.worker_metrics.lock().len(),
            global_queue_depth: self.global_queue_depth.load(Ordering::Relaxed),
            blocking_pool_queue_depth: self.blocking_pool_queue_depth.load(Ordering::Relaxed),
            timer_wheel_ticks: self.timer_wheel_ticks.load(Ordering::Relaxed),
            io_events_processed: self.io_events_processed.load(Ordering::Relaxed),
            uptime: self.start_time.elapsed(),
        }
    }

    pub fn record_task_spawned(&self) {
        self.tasks_spawned.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_task_completed(&self) {
        self.tasks_completed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_task_stolen(&self) {
        self.tasks_stolen.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_steal_attempt(&self) {
        self.steal_attempts.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_global_queue_depth(&self, depth: u64) {
        self.global_queue_depth.store(depth, Ordering::Relaxed);
    }

    pub fn set_blocking_pool_queue_depth(&self, depth: u64) {
        self.blocking_pool_queue_depth
            .store(depth, Ordering::Relaxed);
    }

    pub fn increment_timer_ticks(&self) {
        self.timer_wheel_ticks.fetch_add(1, Ordering::Relaxed);
    }

    pub fn increment_io_events(&self) {
        self.io_events_processed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn register_worker(&self, worker_id: usize) -> Arc<WorkerMetrics> {
        let metrics = Arc::new(WorkerMetrics::new(worker_id));
        self.worker_metrics.lock().push((*metrics).clone());
        metrics
    }

    pub fn get_worker_metrics(&self, worker_id: usize) -> Option<WorkerMetricsSnapshot> {
        self.worker_metrics
            .lock()
            .get(worker_id)
            .map(|m| m.snapshot())
    }

    pub fn all_worker_metrics(&self) -> Vec<WorkerMetricsSnapshot> {
        self.worker_metrics
            .lock()
            .iter()
            .map(|m| m.snapshot())
            .collect()
    }

    pub fn register_task(&self, task_id: u64) -> Arc<TaskMetrics> {
        let metrics = Arc::new(TaskMetrics::new(task_id));
        self.task_metrics.lock().push((*metrics).clone());
        metrics
    }

    pub fn get_task_metrics(&self, task_id: u64) -> Option<TaskMetricsSnapshot> {
        self.task_metrics
            .lock()
            .iter()
            .find(|m| m.task_id == task_id)
            .map(|m| m.snapshot())
    }

    pub fn print_summary(&self) {
        let metrics = self.collect();
        println!("=== Runtime Metrics ===");
        println!("Uptime: {:?}", metrics.uptime);
        println!("Tasks Spawned: {}", metrics.total_tasks_spawned);
        println!("Tasks Completed: {}", metrics.total_tasks_completed);
        println!("Tasks Stolen: {}", metrics.total_tasks_stolen);
        println!("Steal Attempts: {}", metrics.total_steal_attempts);
        println!("Active Workers: {}", metrics.active_workers);
        println!("Global Queue Depth: {}", metrics.global_queue_depth);
        println!(
            "Blocking Pool Queue Depth: {}",
            metrics.blocking_pool_queue_depth
        );
        println!("Timer Wheel Ticks: {}", metrics.timer_wheel_ticks);
        println!("I/O Events Processed: {}", metrics.io_events_processed);
        println!("========================");
    }
}

/// Metrics reporter for periodic reporting
pub struct MetricsReporter {
    collector: Arc<MetricsCollector>,
    interval: Duration,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl MetricsReporter {
    pub fn new(collector: Arc<MetricsCollector>, interval: Duration) -> Self {
        Self {
            collector,
            interval,
            handle: Mutex::new(None),
        }
    }

    pub fn start(&self) {
        let collector = self.collector.clone();
        let interval = self.interval;
        let handle = std::thread::spawn(move || {
            loop {
                std::thread::sleep(interval);
                collector.print_summary();
            }
        });
        *self.handle.lock().unwrap() = Some(handle);
    }

    pub fn stop(&self) {
        if let Some(handle) = self.handle.lock().unwrap().take() {
            // In real impl, would have a shutdown flag
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_metrics_collector() {
        let collector = MetricsCollector::new();
        collector.record_task_spawned();
        collector.record_task_spawned();
        collector.record_task_completed();

        let metrics = collector.collect();
        assert_eq!(metrics.total_tasks_spawned, 2);
        assert_eq!(metrics.total_tasks_completed, 1);
    }

    #[test]
    fn test_worker_metrics() {
        let collector = MetricsCollector::new();
        let worker = collector.register_worker(0);
        worker.tasks_executed.store(10, Ordering::Relaxed);
        worker.tasks_stolen.store(2, Ordering::Relaxed);

        let metrics = collector.get_worker_metrics(0).unwrap();
        assert_eq!(metrics.tasks_executed.load(Ordering::Relaxed), 10);
        assert_eq!(metrics.tasks_stolen.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_task_metrics() {
        let collector = MetricsCollector::new();
        let task = collector.register_task(42);
        task.record_poll(Duration::from_micros(100));
        task.record_poll(Duration::from_micros(200));
        task.mark_completed();

        let metrics = collector.get_task_metrics(42).unwrap();
        assert_eq!(metrics.poll_count.load(Ordering::Relaxed), 2);
        assert_eq!(metrics.avg_poll_time(), Duration::from_micros(150));
        assert!(metrics.total_time() >= Duration::from_micros(300));
    }
}
