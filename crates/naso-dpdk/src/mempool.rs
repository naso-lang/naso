//! Mempool management for DPDK packet buffers (mbufs)

use crate::config::{MempoolConfig, DEFAULT_MBUF_SIZE, DEFAULT_MEMPOOL_CACHE};
use crate::error::{DpdkError, Result};
use crate::packet::Packet;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::Arc;

#[cfg(feature = "dpdk")]
use dpdk_sys;

/// DPDK mempool wrapper for packet buffer management
pub struct Mempool {
    #[cfg(feature = "dpdk")]
    ptr: *mut dpdk_sys::rte_mempool,
    name: String,
    config: MempoolConfig,
    /// Track allocations for debugging
    allocations: Mutex<u64>,
    deallocations: Mutex<u64>,
}

unsafe impl Send for Mempool {}
unsafe impl Sync for Mempool {}

impl Mempool {
    /// Create a new mempool with the given configuration
    pub fn new(config: MempoolConfig) -> Result<Self> {
        let name = format!("naso-mempool-{}", config.socket_id);
        let cname = CString::new(name.clone())
            .map_err(|e| DpdkError::InvalidConfig(format!("Invalid mempool name: {}", e)))?;
        
        #[cfg(feature = "dpdk")]
        {
            let ptr = unsafe {
                dpdk_sys::rte_pktmbuf_pool_create(
                    cname.as_ptr(),
                    config.num_elements,
                    config.cache_size,
                    config.priv_size,
                    config.element_size,
                    config.socket_id,
                )
            };
            
            if ptr.is_null() {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                return Err(DpdkError::MempoolCreationFailed(format!(
                    "rte_pktmbuf_pool_create failed: errno={}", errno
                )));
            }
            
            Ok(Mempool {
                ptr,
                name,
                config,
                allocations: Mutex::new(0),
                deallocations: Mutex::new(0),
            })
        }
        
        #[cfg(not(feature = "dpdk"))]
        {
            Err(DpdkError::FeatureNotEnabled("dpdk feature required for mempool".into()))
        }
    }
    
    /// Get the mempool name
    pub fn name(&self) -> &str {
        &self.name
    }
    
    /// Get the mempool configuration
    pub fn config(&self) -> &MempoolConfig {
        &self.config
    }
    
    /// Get the number of elements in the mempool
    #[cfg(feature = "dpdk")]
    pub fn len(&self) -> u32 {
        unsafe { dpdk_sys::rte_mempool_avail_count(self.ptr) }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn len(&self) -> u32 {
        0
    }
    
    /// Check if mempool is empty
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    
    /// Get the number of allocated elements
    #[cfg(feature = "dpdk")]
    pub fn in_use(&self) -> u32 {
        unsafe { dpdk_sys::rte_mempool_in_use_count(self.ptr) }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn in_use(&self) -> u32 {
        0
    }
    
    /// Get the mempool pointer (for FFI)
    #[cfg(feature = "dpdk")]
    pub fn as_ptr(&self) -> *mut dpdk_sys::rte_mempool {
        self.ptr
    }
    
    /// Allocate a single mbuf
    #[cfg(feature = "dpdk")]
    pub fn alloc(&self) -> Result<Packet> {
        let ptr = unsafe { dpdk_sys::rte_pktmbuf_alloc(self.ptr) };
        if ptr.is_null() {
            *self.allocations.lock() += 1;
            return Err(DpdkError::PacketAllocationFailed("mbuf alloc returned null".into()));
        }
        *self.allocations.lock() += 1;
        Ok(Packet::from_raw(ptr))
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn alloc(&self) -> Result<Packet> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Allocate multiple mbufs
    #[cfg(feature = "dpdk")]
    pub fn alloc_bulk(&self, count: usize) -> Result<Vec<Packet>> {
        let mut packets = Vec::with_capacity(count);
        let mut ptrs: Vec<*mut dpdk_sys::rte_mbuf> = vec![std::ptr::null_mut(); count];
        
        let allocated = unsafe {
            dpdk_sys::rte_pktmbuf_alloc_bulk(self.ptr, ptrs.as_mut_ptr(), count as u32)
        };
        
        if allocated != 0 {
            return Err(DpdkError::PacketAllocationFailed(
                format!("rte_pktmbuf_alloc_bulk allocated {} of {}", allocated, count)
            ));
        }
        
        for ptr in ptrs {
            if ptr.is_null() {
                // Free any already allocated
                for pkt in packets.drain(..) {
                    pkt.free();
                }
                return Err(DpdkError::PacketAllocationFailed("bulk alloc returned null".into()));
            }
            packets.push(Packet::from_raw(ptr));
        }
        
        *self.allocations.lock() += count as u64;
        Ok(packets)
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn alloc_bulk(&self, _count: usize) -> Result<Vec<Packet>> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Free a single mbuf back to the pool
    #[cfg(feature = "dpdk")]
    pub fn free(&self, packet: Packet) {
        unsafe { dpdk_sys::rte_pktmbuf_free(packet.as_ptr()) };
        *self.deallocations.lock() += 1;
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn free(&self, _packet: Packet) {
    }
    
    /// Free multiple mbufs
    #[cfg(feature = "dpdk")]
    pub fn free_bulk(&self, packets: Vec<Packet>) {
        for pkt in packets {
            unsafe { dpdk_sys::rte_pktmbuf_free(pkt.as_ptr()) };
        }
        *self.deallocations.lock() += packets.len() as u64;
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn free_bulk(&self, _packets: Vec<Packet>) {
    }
    
    /// Get allocation statistics
    pub fn stats(&self) -> MempoolStats {
        MempoolStats {
            name: self.name.clone(),
            total: self.config.num_elements,
            available: self.len(),
            in_use: self.in_use(),
            allocations: *self.allocations.lock(),
            deallocations: *self.deallocations.lock(),
        }
    }
    
    /// Reset statistics counters
    pub fn reset_stats(&self) {
        *self.allocations.lock() = 0;
        *self.deallocations.lock() = 0;
    }
}

impl Drop for Mempool {
    fn drop(&mut self) {
        #[cfg(feature = "dpdk")]
        {
            // Note: rte_mempool_free is not typically called as mempools are process-global
            // The memory is reclaimed on process exit
        }
    }
}

/// Mempool builder for convenient construction
pub struct MempoolBuilder {
    config: MempoolConfig,
}

impl MempoolBuilder {
    /// Create a new builder with default configuration
    pub fn new() -> Self {
        Self {
            config: MempoolConfig::default(),
        }
    }
    
    /// Set number of elements
    pub fn num_elements(mut self, count: u32) -> Self {
        self.config.num_elements = count;
        self
    }
    
    /// Set element size
    pub fn element_size(mut self, size: u16) -> Self {
        self.config.element_size = size;
        self
    }
    
    /// Set cache size
    pub fn cache_size(mut self, size: u32) -> Self {
        self.config.cache_size = size;
        self
    }
    
    /// Set socket ID
    pub fn socket_id(mut self, socket: i32) -> Self {
        self.config.socket_id = socket;
        self
    }
    
    /// Set private data size
    pub fn priv_size(mut self, size: u16) -> Self {
        self.config.priv_size = size;
        self
    }
    
    /// Build the mempool
    pub fn build(self) -> Result<Mempool> {
        Mempool::new(self.config)
    }
}

impl Default for MempoolBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Mempool statistics
#[derive(Debug, Clone)]
pub struct MempoolStats {
    pub name: String,
    pub total: u32,
    pub available: u32,
    pub in_use: u32,
    pub allocations: u64,
    pub deallocations: u64,
}

/// Global mempool registry for managing multiple mempools
pub struct MempoolRegistry {
    mempools: Mutex<HashMap<String, Arc<Mempool>>>,
}

impl MempoolRegistry {
    /// Create a new registry
    pub fn new() -> Self {
        Self {
            mempools: Mutex::new(HashMap::new()),
        }
    }
    
    /// Register a mempool
    pub fn register(&self, name: String, mempool: Arc<Mempool>) -> Result<()> {
        let mut map = self.mempools.lock();
        if map.contains_key(&name) {
            return Err(DpdkError::InvalidConfig(format!("Mempool '{}' already registered", name)));
        }
        map.insert(name, mempool);
        Ok(())
    }
    
    /// Get a mempool by name
    pub fn get(&self, name: &str) -> Option<Arc<Mempool>> {
        self.mempools.lock().get(name).cloned()
    }
    
    /// Remove a mempool
    pub fn remove(&self, name: &str) -> Option<Arc<Mempool>> {
        self.mempools.lock().remove(name)
    }
    
    /// List all mempool names
    pub fn list(&self) -> Vec<String> {
        self.mempools.lock().keys().cloned().collect()
    }
    
    /// Get stats for all mempools
    pub fn stats(&self) -> Vec<MempoolStats> {
        self.mempools.lock().values().map(|m| m.stats()).collect()
    }
}

impl Default for MempoolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_mempool_config_default() {
        let config = MempoolConfig::default();
        assert_eq!(config.num_elements, 8192);
        assert_eq!(config.element_size, DEFAULT_MBUF_SIZE);
        assert_eq!(config.cache_size, DEFAULT_MEMPOOL_CACHE);
    }
    
    #[test]
    fn test_mempool_builder() {
        let builder = MempoolBuilder::new()
            .num_elements(16384)
            .cache_size(512)
            .socket_id(1);
        assert_eq!(builder.config.num_elements, 16384);
        assert_eq!(builder.config.cache_size, 512);
        assert_eq!(builder.config.socket_id, 1);
    }
}