//! Write barrier and remembered set for incremental/concurrent GC

use core::sync::atomic::{AtomicUsize, AtomicBool, Ordering};
use parking_lot::Mutex;
use std::sync::Arc;
use crate::object::{ObjectId, Generation};

/// Write barrier for tracking inter-generational references
pub struct WriteBarrier {
    remembered_set: Arc<RememberedSet>,
    enabled: AtomicBool,
    buffer: Mutex<Vec<WriteBarrierEntry>>,
    buffer_threshold: usize,
}

struct WriteBarrierEntry {
    source: ObjectId,
    target_offset: usize,
    target_generation: Generation,
}

impl WriteBarrier {
    pub fn new() -> Self {
        Self {
            remembered_set: Arc::new(RememberedSet::new()),
            enabled: AtomicBool::new(true),
            buffer: Mutex::new(Vec::with_capacity(1024)),
            buffer_threshold: 512,
        }
    }

    pub fn enable(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    pub fn disable(&self) {
        self.enabled.store(false, Ordering::Release);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Record a write to a field that may contain a reference
    pub fn record_write(&self, source: ObjectId, field_offset: usize) {
        if !self.is_enabled() {
            return;
        }

        let mut buffer = self.buffer.lock();
        buffer.push(WriteBarrierEntry {
            source,
            target_offset: field_offset,
            target_generation: Generation::Old, // Conservative assumption
        });

        if buffer.len() >= self.buffer_threshold {
            self.flush_buffer(&mut buffer);
        }
    }

    /// Record a write with known target generation
    pub fn record_write_generation(&self, source: ObjectId, field_offset: usize, target_gen: Generation) {
        if !self.is_enabled() {
            return;
        }

        let mut buffer = self.buffer.lock();
        buffer.push(WriteBarrierEntry {
            source,
            target_offset: field_offset,
            target_generation: target_gen,
        });

        if buffer.len() >= self.buffer_threshold {
            self.flush_buffer(&mut buffer);
        }
    }

    fn flush_buffer(&self, buffer: &mut Vec<WriteBarrierEntry>) {
        for entry in buffer.drain(..) {
            self.remembered_set.add(entry.source, entry.target_offset);
        }
    }

    pub fn flush(&self) {
        let mut buffer = self.buffer.lock();
        self.flush_buffer(&mut buffer);
    }

    /// Register an object for write barrier tracking
    pub fn register_object(&self, object_id: ObjectId) {
        // For now, just add to remembered set with offset 0
        // Real implementation would track object boundaries
        self.remembered_set.add(object_id, 0);
    }

    pub fn get_remembered_set(&self) -> Arc<RememberedSet> {
        self.remembered_set.clone()
    }
}

impl Default for WriteBarrier {
    fn default() -> Self {
        Self::new()
    }
}

/// Remembered set for tracking old-to-young references
pub struct RememberedSet {
    entries: Mutex<Vec<RememberedEntry>>,
    card_table: Option<Arc<CardTable>>,
}

#[derive(Debug, Clone, Copy)]
struct RememberedEntry {
    source: ObjectId,
    target_offset: usize,
    card_index: usize,
}

impl RememberedSet {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::with_capacity(4096)),
            card_table: None,
        }
    }

    pub fn with_card_table(card_table: Arc<CardTable>) -> Self {
        Self {
            entries: Mutex::new(Vec::with_capacity(4096)),
            card_table: Some(card_table),
        }
    }

    pub fn add(&self, source: ObjectId, target_offset: usize) {
        let card_index = target_offset / 512; // 512-byte cards
        let mut entries = self.entries.lock();
        entries.push(RememberedEntry {
            source,
            target_offset,
            card_index,
        });

        if let Some(ref ct) = self.card_table {
            ct.mark_card(card_index);
        }
    }

    pub fn get_entries(&self) -> Vec<RememberedEntry> {
        self.entries.lock().clone()
    }

    pub fn clear(&self) {
        self.entries.lock().clear();
        if let Some(ref ct) = self.card_table {
            ct.clear();
        }
    }

    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }

    /// Iterate over remembered entries
    pub fn iter(&self) -> impl Iterator<Item = RememberedEntry> + '_ {
        self.entries.lock().iter().copied().collect::<Vec<_>>().into_iter()
    }
}

impl Default for RememberedSet {
    fn default() -> Self {
        Self::new()
    }
}

/// Card table for efficient remembered set (one bit per 512 bytes)
pub struct CardTable {
    cards: Vec<AtomicBool>,
    card_size: usize,
}

impl CardTable {
    pub fn new(heap_size: usize, card_size: usize) -> Self {
        let num_cards = (heap_size + card_size - 1) / card_size;
        let cards = (0..num_cards).map(|_| AtomicBool::new(false)).collect();
        Self { cards, card_size }
    }

    pub fn mark_card(&self, index: usize) {
        if index < self.cards.len() {
            self.cards[index].store(true, Ordering::Release);
        }
    }

    pub fn is_marked(&self, index: usize) -> bool {
        if index < self.cards.len() {
            self.cards[index].load(Ordering::Acquire)
        } else {
            false
        }
    }

    pub fn clear(&self) {
        for card in &self.cards {
            card.store(false, Ordering::Release);
        }
    }

    pub fn iter_marked(&self) -> impl Iterator<Item = usize> + '_ {
        self.cards.iter().enumerate().filter_map(|(i, card)| {
            if card.load(Ordering::Acquire) { Some(i) } else { None }
        })
    }

    pub fn card_address(&self, index: usize) -> usize {
        index * self.card_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_write_barrier() {
        let wb = WriteBarrier::new();
        let obj_id = ObjectId::new();
        wb.record_write(obj_id, 0);
        wb.record_write(obj_id, 8);
        wb.flush();
        assert_eq!(wb.get_remembered_set().len(), 2);
    }

    #[test]
    fn test_remembered_set() {
        let rs = RememberedSet::new();
        let obj_id = ObjectId::new();
        rs.add(obj_id, 0);
        rs.add(obj_id, 512);
        assert_eq!(rs.len(), 2);
        rs.clear();
        assert!(rs.is_empty());
    }

    #[test]
    fn test_card_table() {
        let ct = CardTable::new(1024 * 1024, 512);
        ct.mark_card(0);
        ct.mark_card(10);
        assert!(ct.is_marked(0));
        assert!(ct.is_marked(10));
        assert!(!ct.is_marked(5));
        ct.clear();
        assert!(!ct.is_marked(0));
    }
}
