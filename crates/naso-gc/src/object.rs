//! GC object representation and header

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use core::ptr::NonNull;

/// GC object header - stored at the beginning of each managed object
#[repr(C)]
pub struct GcHeader {
    /// Unique object ID
    pub id: ObjectId,
    /// Generation this object belongs to
    pub generation: Generation,
    /// Object size in bytes (including header)
    pub size: usize,
    /// Flags (marked, pinned, finalizable, etc.)
    pub flags: GcFlags,
    /// Forwarding pointer (used during compaction)
    pub forward: AtomicUsize,
    /// Reference count for weak references
    pub weak_count: AtomicU32,
}

/// GC object flags
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum GcFlag {
    /// Object is marked (reachable)
    Marked = 1 << 0,
    /// Object is pinned (cannot be moved)
    Pinned = 1 << 1,
    /// Object has a finalizer
    Finalizable = 1 << 2,
    /// Object is in the remembered set
    Remembered = 1 << 3,
    /// Object is large (allocated directly in old gen)
    Large = 1 << 4,
    /// Object is an array
    Array = 1 << 5,
}

impl GcFlag {
    pub fn bits(self) -> u32 {
        self as u32
    }
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct GcFlags: u32 {
        const MARKED = 1 << 0;
        const PINNED = 1 << 1;
        const FINALIZABLE = 1 << 2;
        const REMEMBERED = 1 << 3;
        const LARGE = 1 << 4;
        const ARRAY = 1 << 5;
    }
}

impl GcHeader {
    pub fn new(id: ObjectId, generation: Generation, size: usize) -> Self {
        Self {
            id,
            generation,
            size,
            flags: GcFlags::empty(),
            forward: AtomicUsize::new(0),
            weak_count: AtomicU32::new(0),
        }
    }

    pub fn is_marked(&self) -> bool {
        self.flags.contains(GcFlags::MARKED)
    }

    pub fn set_marked(&mut self, marked: bool) {
        self.flags.set(GcFlags::MARKED, marked);
    }

    pub fn is_pinned(&self) -> bool {
        self.flags.contains(GcFlags::PINNED)
    }

    pub fn set_pinned(&mut self, pinned: bool) {
        self.flags.set(GcFlags::PINNED, pinned);
    }

    pub fn is_finalizable(&self) -> bool {
        self.flags.contains(GcFlags::FINALIZABLE)
    }

    pub fn set_finalizable(&mut self, finalizable: bool) {
        self.flags.set(GcFlags::FINALIZABLE, finalizable);
    }

    pub fn is_large(&self) -> bool {
        self.flags.contains(GcFlags::LARGE)
    }

    pub fn set_large(&mut self, large: bool) {
        self.flags.set(GcFlags::LARGE, large);
    }

    pub fn get_forward(&self) -> Option<NonNull<u8>> {
        let ptr = self.forward.load(Ordering::Acquire);
        if ptr == 0 { None } else { NonNull::new(ptr as *mut u8) }
    }

    pub fn set_forward(&self, ptr: NonNull<u8>) {
        self.forward.store(ptr.as_ptr() as usize, Ordering::Release);
    }

    pub fn clear_forward(&self) {
        self.forward.store(0, Ordering::Release);
    }

    pub fn increment_weak(&self) {
        self.weak_count.fetch_add(1, Ordering::AcqRel);
    }

    pub fn decrement_weak(&self) -> u32 {
        self.weak_count.fetch_sub(1, Ordering::AcqRel)
    }

    pub fn weak_count(&self) -> u32 {
        self.weak_count.load(Ordering::Acquire)
    }
}

/// Trait for GC-managed objects
pub trait GcObject: Send + Sync {
    fn header(&self) -> &GcHeader;
    fn header_mut(&mut self) -> &mut GcHeader;
    fn size(&self) -> usize { self.header().size }
    fn id(&self) -> ObjectId { self.header().id }
    fn generation(&self) -> Generation { self.header().generation }
    fn set_generation(&mut self, gen: Generation) { self.header_mut().generation = gen; }
    fn is_marked(&self) -> bool { self.header().is_marked() }
    fn set_marked(&mut self, marked: bool) { self.header_mut().set_marked(marked); }
    fn get_forward(&self) -> Option<NonNull<u8>> { self.header().get_forward() }
    fn set_forward(&self, ptr: NonNull<u8>) { self.header().set_forward(ptr); }
}

/// Unique object identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectId(u64);

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

impl ObjectId {
    pub fn new() -> Self {
        Self(NEXT_ID.fetch_add(1, Ordering::Relaxed) as u64)
    }

    pub fn as_u64(&self) -> u64 {
        self.0
    }
}

impl Default for ObjectId {
    fn default() -> Self {
        Self::new()
    }
}

/// GC generations
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Generation {
    /// Young generation (nursery)
    Young = 0,
    /// Old generation (tenured)
    Old = 1,
}

impl Generation {
    pub fn next(&self) -> Self {
        match self {
            Generation::Young => Generation::Old,
            Generation::Old => Generation::Old,
        }
    }

    pub fn is_young(&self) -> bool {
        matches!(self, Generation::Young)
    }

    pub fn is_old(&self) -> bool {
        matches!(self, Generation::Old)
    }
}

impl Default for Generation {
    fn default() -> Self {
        Generation::Young
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_object_id() {
        let id1 = ObjectId::new();
        let id2 = ObjectId::new();
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_gc_flags() {
        let mut flags = GcFlags::empty();
        assert!(!flags.contains(GcFlags::MARKED));
        flags |= GcFlags::MARKED;
        assert!(flags.contains(GcFlags::MARKED));
        flags |= GcFlags::PINNED;
        assert!(flags.contains(GcFlags::PINNED));
    }

    #[test]
    fn test_gc_header() {
        let mut header = GcHeader::new(ObjectId::new(), Generation::Young, 128);
        assert_eq!(header.generation, Generation::Young);
        assert_eq!(header.size, 128);
        assert!(!header.is_marked());
        header.set_marked(true);
        assert!(header.is_marked());
    }

    #[test]
    fn test_generation() {
        assert!(Generation::Young.is_young());
        assert!(Generation::Old.is_old());
        assert_eq!(Generation::Young.next(), Generation::Old);
        assert_eq!(Generation::Old.next(), Generation::Old);
    }
}
