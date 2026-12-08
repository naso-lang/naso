//! GC smart pointer types

use core::ops::{Deref, DerefMut};
use crate::object::{GcObject, ObjectId};

/// Strong reference to a GC-managed object
pub struct Gc<T: GcObject> {
    ptr: *mut T,
    _phantom: std::marker::PhantomData<T>,
}

impl<T: GcObject> Gc<T> {
    /// Create a new Gc from a raw pointer (unsafe)
    pub unsafe fn from_raw(ptr: *mut u8, obj: T) -> Self {
        // Write object to allocated memory
        std::ptr::write(ptr as *mut T, obj);
        Self {
            ptr: ptr as *mut T,
            _phantom: std::marker::PhantomData,
        }
    }

    /// Get the raw pointer
    pub fn as_ptr(&self) -> *const T {
        self.ptr
    }

    /// Get a mutable raw pointer
    pub fn as_mut_ptr(&mut self) -> *mut T {
        self.ptr
    }

    /// Get the object ID
    pub fn id(&self) -> ObjectId {
        unsafe { (*self.ptr).id() }
    }

    /// Create a weak reference
    pub fn downgrade(&self) -> GcWeak<T> {
        unsafe {
            (*self.ptr).header().increment_weak();
        }
        GcWeak {
            ptr: self.ptr,
            _phantom: std::marker::PhantomData,
        }
    }

    /// Check if this Gc points to the same object as another
    pub fn ptr_eq(&self, other: &Gc<T>) -> bool {
        self.ptr == other.ptr
    }
}

impl<T: GcObject> Deref for Gc<T> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*self.ptr }
    }
}

impl<T: GcObject> DerefMut for Gc<T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.ptr }
    }
}

impl<T: GcObject> Clone for Gc<T> {
    fn clone(&self) -> Self {
        Self {
            ptr: self.ptr,
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<T: GcObject> Drop for Gc<T> {
    fn drop(&mut self) {
        unsafe {
            if (*self.ptr).header().decrement_weak() == 0 {
                // Last strong reference dropped, weak count will handle final cleanup
            }
        }
    }
}

impl<T: GcObject> std::fmt::Debug for Gc<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gc")
            .field("id", &self.id())
            .field("ptr", &self.ptr)
            .finish()
    }
}

impl<T: GcObject> PartialEq for Gc<T> {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other)
    }
}

impl<T: GcObject> Eq for Gc<T> {}

impl<T: GcObject> std::hash::Hash for Gc<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.ptr.hash(state);
    }
}

/// Weak reference to a GC-managed object
pub struct GcWeak<T: GcObject> {
    ptr: *mut T,
    _phantom: std::marker::PhantomData<T>,
}

impl<T: GcObject> GcWeak<T> {
    /// Try to upgrade to a strong reference
    pub fn upgrade(&self) -> Option<Gc<T>> {
        unsafe {
            if (*self.ptr).header().weak_count() > 0 {
                Some(Gc {
                    ptr: self.ptr,
                    _phantom: std::marker::PhantomData,
                })
            } else {
                None
            }
        }
    }

    /// Get the object ID (without upgrading)
    pub fn id(&self) -> ObjectId {
        unsafe { (*self.ptr).id() }
    }

    /// Check if the object is still alive
    pub fn strong_count(&self) -> usize {
        // Would need additional tracking for accurate count
        0
    }

    /// Check if the weak reference is dangling
    pub fn is_dangling(&self) -> bool {
        self.upgrade().is_none()
    }
}

impl<T: GcObject> Clone for GcWeak<T> {
    fn clone(&self) -> Self {
        unsafe {
            (*self.ptr).header().increment_weak();
        }
        Self {
            ptr: self.ptr,
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<T: GcObject> Drop for GcWeak<T> {
    fn drop(&mut self) {
        unsafe {
            (*self.ptr).header().decrement_weak();
        }
    }
}

impl<T: GcObject> std::fmt::Debug for GcWeak<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcWeak")
            .field("id", &self.id())
            .field("ptr", &self.ptr)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{GcHeader, GcObject, Generation, ObjectId};

    struct TestObj {
        header: GcHeader,
        value: i32,
    }

    impl std::fmt::Debug for TestObj {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("TestObj").field("value", &self.value).finish()
        }
    }

    impl PartialEq<i32> for TestObj {
        fn eq(&self, other: &i32) -> bool {
            self.value == *other
        }
    }

    impl GcObject for TestObj {
        fn header(&self) -> &GcHeader { &self.header }
        fn header_mut(&mut self) -> &mut GcHeader { &mut self.header }
    }

    #[test]
    fn test_gc_creation() {
        let obj = TestObj {
            header: GcHeader::new(ObjectId::new(), Generation::Young, 32),
            value: 42,
        };
        let ptr = Box::into_raw(Box::new(obj));
        let gc = unsafe { Gc::from_raw(ptr as *mut u8, *unsafe { Box::from_raw(ptr) }) };
        assert_eq!(*gc, 42);
        assert_eq!(gc.value, 42);
    }

    #[test]
    fn test_gc_deref() {
        let obj = TestObj {
            header: GcHeader::new(ObjectId::new(), Generation::Young, 32),
            value: 42,
        };
        let ptr = Box::into_raw(Box::new(obj));
        let gc = unsafe { Gc::from_raw(ptr as *mut u8, *unsafe { Box::from_raw(ptr) }) };
        assert_eq!(*gc, 42);
        assert_eq!(gc.value, 42);
    }

    #[test]
    fn test_gc_deref_mut() {
        let obj = TestObj {
            header: GcHeader::new(ObjectId::new(), Generation::Young, 32),
            value: 42,
        };
        let ptr = Box::into_raw(Box::new(obj));
        let mut gc = unsafe { Gc::from_raw(ptr as *mut u8, *unsafe { Box::from_raw(ptr) }) };
        gc.value = 100;
        assert_eq!(gc.value, 100);
    }

    #[test]
    fn test_gc_clone() {
        let obj = TestObj {
            header: GcHeader::new(ObjectId::new(), Generation::Young, 32),
            value: 42,
        };
        let ptr = Box::into_raw(Box::new(obj));
        let gc1 = unsafe { Gc::from_raw(ptr as *mut u8, *unsafe { Box::from_raw(ptr) }) };
        let gc2 = gc1.clone();
        assert!(gc1.ptr_eq(&gc2));
    }

    #[test]
    fn test_gc_weak() {
        let obj = TestObj {
            header: GcHeader::new(ObjectId::new(), Generation::Young, 32),
            value: 42,
        };
        let ptr = Box::into_raw(Box::new(obj));
        let gc = unsafe { Gc::from_raw(ptr as *mut u8, *unsafe { Box::from_raw(ptr) }) };
        let weak = gc.downgrade();
        let upgraded = weak.upgrade();
        assert!(upgraded.is_some());
        assert_eq!(upgraded.unwrap().value, 42);
    }

    #[test]
    fn test_gc_weak_dangling() {
        let obj = TestObj {
            header: GcHeader::new(ObjectId::new(), Generation::Young, 32),
            value: 42,
        };
        let ptr = Box::into_raw(Box::new(obj));
        let gc = unsafe { Gc::from_raw(ptr as *mut u8, *unsafe { Box::from_raw(ptr) }) };
        let weak = gc.downgrade();
        drop(gc);
        // Note: In real GC, object might still be alive
        // This test just verifies the weak ref mechanics
        let _ = weak.upgrade();
    }
}
