//! Thread-safe completion queue using mutex (replaces lock-free ring buffer for reliability)

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::epoll_thread::Completion;

/// Thread-safe completion queue
#[derive(Clone)]
pub struct CompletionQueue {
    inner: Arc<Mutex<VecDeque<Completion>>>,
}

impl CompletionQueue {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    /// Push a completion (producer)
    pub fn push(&self, completion: Completion) {
        let mut queue = self.inner.lock().unwrap();
        queue.push_back(completion);
    }

    /// Pop a completion (consumer)
    pub fn pop(&self) -> Option<Completion> {
        let mut queue = self.inner.lock().unwrap();
        queue.pop_front()
    }

    /// Get current length
    pub fn len(&self) -> usize {
        let queue = self.inner.lock().unwrap();
        queue.len()
    }

    /// Check if empty
    pub fn is_empty(&self) -> bool {
        let queue = self.inner.lock().unwrap();
        queue.is_empty()
    }

    /// Pop all completions (drain the queue)
    pub fn pop_all(&self) -> Vec<Completion> {
        let mut queue = self.inner.lock().unwrap();
        queue.drain(..).collect()
    }
}

impl Default for CompletionQueue {
    fn default() -> Self {
        Self::new()
    }
}
