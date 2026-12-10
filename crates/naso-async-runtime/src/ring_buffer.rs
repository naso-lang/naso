//! Lock-free SPSC (Single Producer, Single Consumer) Ring Buffer
//!
//! Uses atomic head/tail indices for zero-contention operation.
//! Cache-line aligned to prevent false sharing.

use std::alloc::{Layout, alloc};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// Cache line size for alignment (typical x86_64)
#[allow(dead_code)]
const CACHE_LINE_SIZE: usize = 64;

/// Padding to align to cache line boundaries
#[repr(align(64))]
struct CacheAligned<T> {
    value: T,
}

impl<T> CacheAligned<T> {
    fn new(value: T) -> Self {
        Self { value }
    }

    fn get(&self) -> &T {
        &self.value
    }

    #[allow(dead_code)]
    fn get_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

/// Lock-free SPSC Ring Buffer
///
/// Producer pushes to `tail`, consumer pops from `head`.
/// Both indices are atomic for thread-safe access.
pub struct RingBuffer<T> {
    /// Ring buffer storage (power of 2 capacity)
    buffer: NonNull<T>,
    /// Capacity (must be power of 2)
    capacity: u32,
    /// Mask for modulo arithmetic (capacity - 1)
    mask: u32,
    /// Producer index (where to write next)
    tail: CacheAligned<AtomicU32>,
    /// Consumer index (where to read next)
    head: CacheAligned<AtomicU32>,
    /// Layout for deallocation
    layout: Layout,
    _marker: std::marker::PhantomData<T>,
}

impl<T> RingBuffer<T> {
    /// Create a new ring buffer with the given capacity (rounded up to power of 2)
    pub fn new(capacity: usize) -> Self {
        // Round up to next power of 2
        let capacity = capacity.next_power_of_two();
        let capacity = capacity.max(2) as u32;
        let mask = capacity - 1;

        let layout = Layout::array::<T>(capacity as usize).expect("Ring buffer too large");
        let buffer = unsafe { alloc(layout) as *mut T };
        let buffer = NonNull::new(buffer).expect("Failed to allocate ring buffer");

        Self {
            buffer,
            capacity,
            mask,
            tail: CacheAligned::new(AtomicU32::new(0)),
            head: CacheAligned::new(AtomicU32::new(0)),
            layout,
            _marker: std::marker::PhantomData,
        }
    }

    /// Push an item to the ring buffer (producer only)
    ///
    /// Returns true if pushed, false if full.
    pub fn push(&self, item: T) -> bool {
        let tail = self.tail.get().load(Ordering::Relaxed);
        let head = self.head.get().load(Ordering::Acquire);
        let next_tail = tail.wrapping_add(1);

        // Check if full: (next_tail & mask) == (head & mask)
        // This correctly handles wrapping since we use power-of-2 capacity
        if (next_tail & self.mask) == (head & self.mask) {
            return false;
        }

        // Write item
        unsafe {
            self.buffer
                .as_ptr()
                .add((tail & self.mask) as usize)
                .write(item);
        }

        // Publish the new tail with SeqCst for stronger ordering
        self.tail.get().store(next_tail, Ordering::SeqCst);
        true
    }

    /// Pop an item from the ring buffer (consumer only)
    ///
    /// Returns Some(item) if available, None if empty.
    pub fn pop(&self) -> Option<T> {
        let head = self.head.get().load(Ordering::Relaxed);
        let tail = self.tail.get().load(Ordering::Acquire);

        // Check if empty: (head & mask) == (tail & mask)
        if (head & self.mask) == (tail & self.mask) {
            return None;
        }

        // Read item
        let item = unsafe { self.buffer.as_ptr().add((head & self.mask) as usize).read() };

        // Publish the new head with SeqCst for stronger ordering
        self.head
            .get()
            .store(head.wrapping_add(1), Ordering::SeqCst);
        Some(item)
    }

    /// Check if the ring buffer is empty
    pub fn is_empty(&self) -> bool {
        let head = self.head.get().load(Ordering::Acquire);
        let tail = self.tail.get().load(Ordering::Acquire);
        (head & self.mask) == (tail & self.mask)
    }

    /// Check if the ring buffer is full
    pub fn is_full(&self) -> bool {
        let tail = self.tail.get().load(Ordering::Acquire);
        let head = self.head.get().load(Ordering::Acquire);
        (tail.wrapping_add(1) & self.mask) == (head & self.mask)
    }

    /// Get the current length (approximate, not atomic)
    pub fn len(&self) -> usize {
        let head = self.head.get().load(Ordering::Acquire);
        let tail = self.tail.get().load(Ordering::Acquire);
        (tail.wrapping_sub(head) & self.mask) as usize
    }

    /// Get the capacity
    pub fn capacity(&self) -> usize {
        self.capacity as usize
    }
}

impl<T> Drop for RingBuffer<T> {
    fn drop(&mut self) {
        // Drain remaining items
        while self.pop().is_some() {}

        // Deallocate buffer
        unsafe {
            std::alloc::dealloc(self.buffer.as_ptr() as *mut u8, self.layout);
        }
    }
}

// Safety: RingBuffer is Send + Sync when T is Send
unsafe impl<T: Send> Send for RingBuffer<T> {}
unsafe impl<T: Send> Sync for RingBuffer<T> {}

/// Ring buffer with Arc for sharing between threads
pub type SharedRingBuffer<T> = Arc<RingBuffer<T>>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn test_ring_buffer_push_pop() {
        let ring = RingBuffer::<u64>::new(16);
        assert!(ring.push(42));
        assert_eq!(ring.pop(), Some(42));
        assert_eq!(ring.pop(), None);
    }

    #[test]
    fn test_ring_buffer_full() {
        let ring = RingBuffer::<u64>::new(4); // capacity 4, usable 3
        assert!(ring.push(1));
        assert!(ring.push(2));
        assert!(ring.push(3));
        assert!(!ring.push(4)); // full
        assert_eq!(ring.pop(), Some(1));
        assert!(ring.push(4));
        assert_eq!(ring.pop(), Some(2));
        assert_eq!(ring.pop(), Some(3));
        assert_eq!(ring.pop(), Some(4));
        assert_eq!(ring.pop(), None);
    }

    #[test]
    fn test_ring_buffer_concurrent() {
        let ring = Arc::new(RingBuffer::<u64>::new(16384));
        let ring_producer = ring.clone();
        let ring_consumer = ring.clone();

        let producer = thread::spawn(move || {
            for i in 0..10000 {
                while !ring_producer.push(i) {
                    std::hint::spin_loop();
                }
            }
        });

        let consumer = thread::spawn(move || {
            let mut count = 0;
            while count < 10000 {
                if let Some(val) = ring_consumer.pop() {
                    assert_eq!(val, count);
                    count += 1;
                } else {
                    std::hint::spin_loop();
                }
            }
        });

        producer.join().unwrap();
        consumer.join().unwrap();
        assert!(ring.is_empty());
    }
}
