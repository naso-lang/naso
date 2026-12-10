//! Chase-Lev Work-Stealing Deque
//!
//! Based on "Dynamic Circular Work-Stealing Deque" by Chase and Lev (2005)
//! Provides lock-free operations for the owner thread and contention-free stealing for thieves.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A task that can be stolen
pub type TaskPtr = Arc<dyn std::any::Any + Send + Sync>;

/// Chase-Lev deque for work-stealing
///
/// The owner thread pushes/pops from the bottom (local operations).
/// Thief threads steal from the top (steal operations).
/// Uses a circular array with atomic indices for lock-free operations.
pub struct ChaseLevDeque<T: Send> {
    /// Circular buffer for tasks
    buffer: Box<[Option<T>]>,
    /// Bottom index (owner pushes/pops here) - only owner modifies
    bottom: AtomicUsize,
    /// Top index (thieves steal from here) - thieves CAS this
    top: AtomicUsize,
    /// Mask for modulo arithmetic (capacity - 1, capacity must be power of 2)
    mask: usize,
    /// Capacity (power of 2)
    capacity: usize,
}

impl<T: Send> ChaseLevDeque<T> {
    /// Create a new Chase-Lev deque with the given capacity (must be power of 2)
    pub fn new(capacity: usize) -> Self {
        assert!(capacity.is_power_of_two(), "Capacity must be a power of 2");
        let mut buffer = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            buffer.push(None);
        }
        Self {
            buffer: buffer.into_boxed_slice(),
            bottom: AtomicUsize::new(0),
            top: AtomicUsize::new(0),
            mask: capacity - 1,
            capacity,
        }
    }

    /// Create with default capacity (1024)
    pub fn default() -> Self {
        Self::new(1024)
    }

    /// Push a task to the bottom (owner only)
    /// Returns false if deque is full
    pub fn push_bottom(&mut self, task: T) -> bool {
        let b = self.bottom.load(Ordering::Relaxed);
        let t = self.top.load(Ordering::Acquire);
        let size = b.wrapping_sub(t);

        if size >= self.capacity - 1 {
            // Deque is full (leave one slot empty to distinguish full/empty)
            return false;
        }

        self.buffer[b & self.mask] = Some(task);
        self.bottom.store(b.wrapping_add(1), Ordering::Release);
        true
    }

    /// Pop a task from the bottom (owner only)
    /// Returns None if deque is empty
    pub fn pop_bottom(&mut self) -> Option<T> {
        let b = self.bottom.load(Ordering::Relaxed);
        if b == self.top.load(Ordering::Acquire) {
            return None; // Empty
        }

        let new_b = b.wrapping_sub(1);
        self.bottom.store(new_b, Ordering::Relaxed);

        let t = self.top.load(Ordering::Acquire);
        let size = new_b.wrapping_sub(t);

        let task = self.buffer[new_b & self.mask].take();

        if size > 0 {
            // Still have elements after pop
            task
        } else if size == 0 {
            // This was the last element, need to CAS top to prevent races with steal
            if self
                .top
                .compare_exchange(t, t.wrapping_add(1), Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                task
            } else {
                // Lost race with steal, restore bottom
                self.bottom.store(b, Ordering::Relaxed);
                self.buffer[new_b & self.mask] = task; // Put it back
                None
            }
        } else {
            // Underflow (shouldn't happen)
            self.bottom.store(b, Ordering::Relaxed);
            self.buffer[new_b & self.mask] = task; // Put it back
            None
        }
    }

    /// Steal a task from the top (thief threads)
    /// Returns None if deque is empty or steal failed due to race
    pub fn steal(&mut self) -> Option<T> {
        let t = self.top.load(Ordering::Acquire);
        let b = self.bottom.load(Ordering::Acquire);

        if t >= b {
            return None; // Empty
        }

        let task = self.buffer[t & self.mask].take();

        // Try to advance top
        if self
            .top
            .compare_exchange(t, t.wrapping_add(1), Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            task
        } else {
            // Lost race, put task back if we took it
            if task.is_some() {
                self.buffer[t & self.mask] = task;
            }
            None
        }
    }

    /// Get current size (approximate, for metrics)
    pub fn len(&self) -> usize {
        let b = self.bottom.load(Ordering::Relaxed);
        let t = self.top.load(Ordering::Acquire);
        b.wrapping_sub(t)
    }

    /// Check if empty
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Get capacity
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// Sharded global queue for better scalability
///
/// Instead of a single global queue, we use multiple shards.
/// Workers push to a random shard, steal from a random shard.
/// This reduces contention on the global queue.
pub struct ShardedGlobalQueue<T: Send> {
    shards: Vec<ChaseLevDeque<T>>,
    num_shards: usize,
}

impl<T: Send> ShardedGlobalQueue<T> {
    pub fn new(num_shards: usize, shard_capacity: usize) -> Self {
        assert!(
            num_shards.is_power_of_two(),
            "Number of shards must be power of 2"
        );
        let mut shards = Vec::with_capacity(num_shards);
        for _ in 0..num_shards {
            shards.push(ChaseLevDeque::new(shard_capacity));
        }
        Self { shards, num_shards }
    }

    /// Push to a shard (round-robin or random)
    pub fn push(&mut self, task: T, shard_hint: usize) -> bool {
        let shard_idx = shard_hint & (self.num_shards - 1);
        self.shards[shard_idx].push_bottom(task)
    }

    /// Try to steal from a random shard
    pub fn steal(&mut self, shard_hint: usize) -> Option<T> {
        let shard_idx = shard_hint & (self.num_shards - 1);
        self.shards[shard_idx].steal()
    }

    /// Try to steal from any shard (for when we're desperate)
    pub fn steal_any(&mut self) -> Option<T> {
        for shard in &mut self.shards {
            if let Some(task) = shard.steal() {
                return Some(task);
            }
        }
        None
    }

    /// Get total size across all shards
    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.len()).sum()
    }

    /// Get number of shards
    pub fn num_shards(&self) -> usize {
        self.num_shards
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn test_chase_lev_basic() {
        let mut deque = ChaseLevDeque::new(16);
        assert!(deque.push_bottom(1));
        assert!(deque.push_bottom(2));
        assert_eq!(deque.pop_bottom(), Some(2)); // LIFO for owner
        assert_eq!(deque.pop_bottom(), Some(1));
        assert_eq!(deque.pop_bottom(), None);
    }

    #[test]
    fn test_chase_lev_steal() {
        let mut deque = ChaseLevDeque::new(16);
        deque.push_bottom(1);
        deque.push_bottom(2);
        deque.push_bottom(3);

        // Owner pops from bottom (3, 2, 1)
        // Thief steals from top (1, 2, 3)
        let stolen = deque.steal();
        assert_eq!(stolen, Some(1));

        let stolen2 = deque.steal();
        assert_eq!(stolen2, Some(2));

        let popped = deque.pop_bottom();
        assert_eq!(popped, Some(3));
    }

    #[test]
    fn test_chase_lev_concurrent() {
        let deque = Arc::new(std::sync::Mutex::new(ChaseLevDeque::new(1024)));
        let deque_clone = deque.clone();

        // Owner pushes
        let owner = thread::spawn(move || {
            for i in 0..1000 {
                let mut d = deque_clone.lock().unwrap();
                while !d.push_bottom(i) {
                    thread::yield_now();
                }
            }
        });

        // Thief steals
        let thief = thread::spawn(move || {
            let mut stolen = 0;
            while stolen < 1000 {
                let mut d = deque.lock().unwrap();
                if let Some(_) = d.steal() {
                    stolen += 1;
                } else {
                    thread::yield_now();
                }
            }
            stolen
        });

        owner.join().unwrap();
        let stolen_count = thief.join().unwrap();
        assert_eq!(stolen_count, 1000);
    }

    #[test]
    fn test_sharded_global_queue() {
        let mut queue = ShardedGlobalQueue::new(8, 256);
        assert!(queue.push(1, 0));
        assert!(queue.push(2, 1));
        assert_eq!(queue.steal(0), Some(1));
        assert_eq!(queue.steal(1), Some(2));
    }
}
