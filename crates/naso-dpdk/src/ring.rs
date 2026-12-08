//! Lock-free ring buffers for inter-core packet passing

use crate::error::{DpdkError, Result};
use parking_lot::Mutex;
use std::ffi::CString;
use std::sync::Arc;

#[cfg(feature = "dpdk")]
use dpdk_sys;

/// Ring buffer wrapper for lock-free packet passing
pub struct Ring {
    #[cfg(feature = "dpdk")]
    ptr: *mut dpdk_sys::rte_ring,
    name: String,
    size: u32,
    flags: u32,
    /// Track enqueue/dequeue counts
    enqueues: Mutex<u64>,
    dequeues: Mutex<u64>,
    enqueue_failed: Mutex<u64>,
    dequeue_failed: Mutex<u64>,
}

unsafe impl Send for Ring {}
unsafe impl Sync for Ring {}

impl Ring {
    /// Create a new ring
    pub fn new(name: &str, size: u32, socket_id: i32, flags: u32) -> Result<Self> {
        let cname = CString::new(name)
            .map_err(|e| DpdkError::InvalidConfig(format!("Invalid ring name: {}", e)))?;
        
        #[cfg(feature = "dpdk")]
        {
            // Size must be power of 2
            if !size.is_power_of_two() {
                return Err(DpdkError::InvalidConfig("Ring size must be power of 2".into()));
            }
            
            let ptr = unsafe {
                dpdk_sys::rte_ring_create(
                    cname.as_ptr(),
                    size,
                    socket_id as u32,
                    flags,
                )
            };
            
            if ptr.is_null() {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                return Err(DpdkError::RingCreationFailed(format!(
                    "rte_ring_create failed: errno={}", errno
                )));
            }
            
            Ok(Ring {
                ptr,
                name: name.to_string(),
                size,
                flags,
                enqueues: Mutex::new(0),
                dequeues: Mutex::new(0),
                enqueue_failed: Mutex::new(0),
                dequeue_failed: Mutex::new(0),
            })
        }
        
        #[cfg(not(feature = "dpdk"))]
        {
            Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
        }
    }
    
    /// Create a single-producer/single-consumer ring
    #[cfg(feature = "dpdk")]
    pub fn new_sp_sc(name: &str, size: u32, socket_id: i32) -> Result<Self> {
        Self::new(name, size, socket_id, dpdk_sys::RING_F_SP_ENQ | dpdk_sys::RING_F_SC_DEQ)
    }
    
    /// Create a multi-producer/single-consumer ring
    #[cfg(feature = "dpdk")]
    pub fn new_mp_sc(name: &str, size: u32, socket_id: i32) -> Result<Self> {
        Self::new(name, size, socket_id, dpdk_sys::RING_F_MP_RTS_ENQ | dpdk_sys::RING_F_SC_DEQ)
    }
    
    /// Create a single-producer/multi-consumer ring
    #[cfg(feature = "dpdk")]
    pub fn new_sp_mc(name: &str, size: u32, socket_id: i32) -> Result<Self> {
        Self::new(name, size, socket_id, dpdk_sys::RING_F_SP_ENQ | dpdk_sys::RING_F_MC_DEQ)
    }
    
    /// Create a multi-producer/multi-consumer ring
    #[cfg(feature = "dpdk")]
    pub fn new_mp_mc(name: &str, size: u32, socket_id: i32) -> Result<Self> {
        Self::new(name, size, socket_id, dpdk_sys::RING_F_MP_RTS_ENQ | dpdk_sys::RING_F_MC_DEQ)
    }
    
    /// Get ring name
    pub fn name(&self) -> &str {
        &self.name
    }
    
    /// Get ring size
    pub fn size(&self) -> u32 {
        self.size
    }
    
    /// Get ring flags
    pub fn flags(&self) -> u32 {
        self.flags
    }
    
    /// Get ring pointer (for FFI)
    #[cfg(feature = "dpdk")]
    pub fn as_ptr(&self) -> *mut dpdk_sys::rte_ring {
        self.ptr
    }
    
    /// Enqueue a single element
    #[cfg(feature = "dpdk")]
    pub fn enqueue(&self, obj: *mut std::ffi::c_void) -> Result<()> {
        let ret = unsafe { dpdk_sys::rte_ring_enqueue(self.ptr, obj) };
        if ret == 0 {
            *self.enqueues.lock() += 1;
            Ok(())
        } else if ret == -dpdk_sys::ENOBUFS {
            *self.enqueue_failed.lock() += 1;
            Err(DpdkError::RingFull(self.name.clone()))
        } else {
            *self.enqueue_failed.lock() += 1;
            Err(DpdkError::RingFull(format!("enqueue failed: {}", ret)))
        }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn enqueue(&self, _obj: *mut std::ffi::c_void) -> Result<()> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Enqueue multiple elements
    #[cfg(feature = "dpdk")]
    pub fn enqueue_bulk(&self, objs: &[*mut std::ffi::c_void]) -> Result<u32> {
        let count = objs.len() as u32;
        let ret = unsafe {
            dpdk_sys::rte_ring_enqueue_bulk(
                self.ptr,
                objs.as_ptr() as *mut _,
                count,
                std::ptr::null_mut(),
            )
        };
        
        if ret == count {
            *self.enqueues.lock() += count as u64;
            Ok(count)
        } else {
            *self.enqueue_failed.lock() += (count - ret) as u64;
            Err(DpdkError::RingFull(format!("enqueue_bulk: {} of {}", ret, count)))
        }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn enqueue_bulk(&self, _objs: &[*mut std::ffi::c_void]) -> Result<u32> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Dequeue a single element
    #[cfg(feature = "dpdk")]
    pub fn dequeue(&self) -> Result<*mut std::ffi::c_void> {
        let mut obj = std::ptr::null_mut();
        let ret = unsafe { dpdk_sys::rte_ring_dequeue(self.ptr, &mut obj) };
        if ret == 0 {
            *self.dequeues.lock() += 1;
            Ok(obj)
        } else if ret == -dpdk_sys::ENOENT {
            *self.dequeue_failed.lock() += 1;
            Err(DpdkError::RingEmpty(self.name.clone()))
        } else {
            *self.dequeue_failed.lock() += 1;
            Err(DpdkError::RingEmpty(format!("dequeue failed: {}", ret)))
        }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn dequeue(&self) -> Result<*mut std::ffi::c_void> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Dequeue multiple elements
    #[cfg(feature = "dpdk")]
    pub fn dequeue_bulk(&self, objs: &mut [*mut std::ffi::c_void]) -> Result<u32> {
        let count = objs.len() as u32;
        let ret = unsafe {
            dpdk_sys::rte_ring_dequeue_bulk(
                self.ptr,
                objs.as_mut_ptr() as *mut _,
                count,
                std::ptr::null_mut(),
            )
        };
        
        if ret > 0 {
            *self.dequeues.lock() += ret as u64;
            Ok(ret)
        } else {
            *self.dequeue_failed.lock() += count as u64;
            Err(DpdkError::RingEmpty(self.name.clone()))
        }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn dequeue_bulk(&self, _objs: &mut [*mut std::ffi::c_void]) -> Result<u32> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Get number of elements in ring
    #[cfg(feature = "dpdk")]
    pub fn count(&self) -> u32 {
        unsafe { dpdk_sys::rte_ring_count(self.ptr) }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn count(&self) -> u32 {
        0
    }
    
    /// Get free space in ring
    #[cfg(feature = "dpdk")]
    pub fn free_count(&self) -> u32 {
        unsafe { dpdk_sys::rte_ring_free_count(self.ptr) }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn free_count(&self) -> u32 {
        0
    }
    
    /// Check if ring is empty
    #[cfg(feature = "dpdk")]
    pub fn is_empty(&self) -> bool {
        unsafe { dpdk_sys::rte_ring_empty(self.ptr) != 0 }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn is_empty(&self) -> bool {
        true
    }
    
    /// Check if ring is full
    #[cfg(feature = "dpdk")]
    pub fn is_full(&self) -> bool {
        unsafe { dpdk_sys::rte_ring_full(self.ptr) != 0 }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn is_full(&self) -> bool {
        false
    }
    
    /// Get ring statistics
    pub fn stats(&self) -> RingStats {
        RingStats {
            name: self.name.clone(),
            size: self.size,
            count: self.count(),
            free: self.free_count(),
            enqueues: *self.enqueues.lock(),
            dequeues: *self.dequeues.lock(),
            enqueue_failed: *self.enqueue_failed.lock(),
            dequeue_failed: *self.dequeue_failed.lock(),
        }
    }
    
    /// Reset statistics
    pub fn reset_stats(&self) {
        *self.enqueues.lock() = 0;
        *self.dequeues.lock() = 0;
        *self.enqueue_failed.lock() = 0;
        *self.dequeue_failed.lock() = 0;
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        #[cfg(feature = "dpdk")]
        {
            // Ring is process-global, not freed on drop
        }
    }
}

/// Ring builder for convenient construction
pub struct RingBuilder {
    name: String,
    size: u32,
    socket_id: i32,
    sp_enq: bool,
    sc_deq: bool,
}

impl RingBuilder {
    /// Create a new builder
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            size: 1024,
            socket_id: 0,
            sp_enq: false,
            sc_deq: false,
        }
    }
    
    /// Set ring size (must be power of 2)
    pub fn size(mut self, size: u32) -> Self {
        self.size = size;
        self
    }
    
    /// Set socket ID
    pub fn socket_id(mut self, socket: i32) -> Self {
        self.socket_id = socket;
        self
    }
    
    /// Single producer enqueue
    pub fn sp_enq(mut self) -> Self {
        self.sp_enq = true;
        self
    }
    
    /// Single consumer dequeue
    pub fn sc_deq(mut self) -> Self {
        self.sc_deq = true;
        self
    }
    
    /// Build the ring
    #[cfg(feature = "dpdk")]
    pub fn build(self) -> Result<Ring> {
        let flags = 0
            | if self.sp_enq { dpdk_sys::RING_F_SP_ENQ } else { dpdk_sys::RING_F_MP_RTS_ENQ }
            | if self.sc_deq { dpdk_sys::RING_F_SC_DEQ } else { dpdk_sys::RING_F_MC_DEQ };
        
        Ring::new(&self.name, self.size, self.socket_id, flags)
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn build(self) -> Result<Ring> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
}

/// Ring statistics
#[derive(Debug, Clone)]
pub struct RingStats {
    pub name: String,
    pub size: u32,
    pub count: u32,
    pub free: u32,
    pub enqueues: u64,
    pub dequeues: u64,
    pub enqueue_failed: u64,
    pub dequeue_failed: u64,
}

/// Global ring registry
pub struct RingRegistry {
    rings: Mutex<std::collections::HashMap<String, Arc<Ring>>>,
}

impl RingRegistry {
    /// Create a new registry
    pub fn new() -> Self {
        Self {
            rings: Mutex::new(std::collections::HashMap::new()),
        }
    }
    
    /// Register a ring
    pub fn register(&self, name: String, ring: Arc<Ring>) -> Result<()> {
        let mut map = self.rings.lock();
        if map.contains_key(&name) {
            return Err(DpdkError::InvalidConfig(format!("Ring '{}' already registered", name)));
        }
        map.insert(name, ring);
        Ok(())
    }
    
    /// Get a ring by name
    pub fn get(&self, name: &str) -> Option<Arc<Ring>> {
        self.rings.lock().get(name).cloned()
    }
    
    /// List all ring names
    pub fn list(&self) -> Vec<String> {
        self.rings.lock().keys().cloned().collect()
    }
    
    /// Get stats for all rings
    pub fn stats(&self) -> Vec<RingStats> {
        self.rings.lock().values().map(|r| r.stats()).collect()
    }
}

impl Default for RingRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_ring_builder() {
        let builder = RingBuilder::new("test")
            .size(2048)
            .socket_id(1)
            .sp_enq()
            .sc_deq();
        assert_eq!(builder.size, 2048);
        assert_eq!(builder.socket_id, 1);
        assert!(builder.sp_enq);
        assert!(builder.sc_deq);
    }
}