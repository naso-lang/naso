//! L4/L7 Load Balancer using XDP
//!
//! High-performance load balancing at line rate using eBPF XDP programs.

use crate::config::XdpConfig;
use crate::error::{XdpError, Result};
use crate::xdp_program::{XdpProgram, BpfMap};
use crate::async_integration::XdpRuntime;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

/// Load balancing algorithm
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalancingAlgorithm {
    /// Round-robin
    RoundRobin,
    /// Least connections
    LeastConnections,
    /// Source IP hash
    SourceIpHash,
    /// 5-tuple hash
    FiveTupleHash,
    /// Consistent hashing
    ConsistentHash,
}

/// Backend server
#[derive(Debug, Clone)]
pub struct Backend {
    pub address: SocketAddr,
    pub weight: u32,
    pub healthy: bool,
    pub connections: u64,
    pub max_connections: u64,
}

impl Backend {
    pub fn new(address: SocketAddr) -> Self {
        Self {
            address,
            weight: 1,
            healthy: true,
            connections: 0,
            max_connections: 10000,
        }
    }
    
    pub fn with_weight(mut self, weight: u32) -> Self {
        self.weight = weight;
        self
    }
    
    pub fn with_max_connections(mut self, max: u64) -> Self {
        self.max_connections = max;
        self
    }
}

/// Load balancer using XDP
pub struct LoadBalancer {
    xdp: Arc<XdpRuntime>,
    backends: Mutex<Vec<Backend>>,
    algorithm: BalancingAlgorithm,
    backend_map: Mutex<Option<BpfMap>>,
    health_check_interval: std::time::Duration,
    last_health_check: Mutex<std::time::Instant>,
    sticky_sessions: Mutex<HashMap<u32, usize>>, // hash -> backend index
}

impl LoadBalancer {
    /// Create a new load balancer
    pub fn new(xdp: &Arc<XdpRuntime>) -> Result<Self> {
        Ok(LoadBalancer {
            xdp: xdp.clone(),
            backends: Mutex::new(Vec::new()),
            algorithm: BalancingAlgorithm::RoundRobin,
            backend_map: Mutex::new(None),
            health_check_interval: std::time::Duration::from_secs(10),
            last_health_check: Mutex::new(std::time::Instant::now()),
            sticky_sessions: Mutex::new(HashMap::new()),
        })
    }
    
    /// Add a backend server
    pub fn add_backend(&self, address: impl Into<SocketAddr>) -> Result<()> {
        let backend = Backend::new(address.into());
        self.backends.lock().push(backend);
        Ok(())
    }
    
    /// Add backend with weight
    pub fn add_backend_weighted(&self, address: impl Into<SocketAddr>, weight: u32) -> Result<()> {
        let mut backend = Backend::new(address.into());
        backend.weight = weight;
        self.backends.lock().push(backend);
        Ok(())
    }
    
    /// Remove a backend
    pub fn remove_backend(&self, address: impl Into<SocketAddr>) -> Result<()> {
        let addr = address.into();
        self.backends.lock().retain(|b| b.address != addr);
        self.sticky_sessions.lock().retain(|_, idx| {
            self.backends.lock().get(*idx).map(|b| b.address == addr).unwrap_or(false)
        });
        Ok(())
    }
    
    /// Set balancing algorithm
    pub fn set_algorithm(&self, algorithm: BalancingAlgorithm) {
        self.algorithm = algorithm;
    }
    
    /// Enable load balancer (attach XDP program)
    pub fn enable(&self) -> Result<()> {
        #[cfg(feature = "ebpf")]
        {
            let config = self.xdp.config();
            let program = XdpProgram::from_bytecode(crate::builtin::LB_PROGRAM, config.program.clone())?;
            
            program.attach(&config.interface, 0, config.xdp_flags)?;
            
            // Get backend map
            let map = program.map("backends")
                .ok_or_else(|| XdpError::MapNotFound("backends".into()))?;
            
            *self.backend_map.lock() = Some(map);
            
            // Populate backends
            self.update_backend_map()?;
            
            Ok(())
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
    
    /// Disable load balancer
    pub fn disable(&self) -> Result<()> {
        // Detach would happen via program drop
        *self.backend_map.lock() = None;
        Ok(())
    }
    
    /// Update backend map in kernel
    fn update_backend_map(&self) -> Result<()> {
        #[cfg(feature = "ebpf")]
        {
            let backends = self.backends.lock();
            let map = self.backend_map.lock();
            
            if let Some(map) = map.as_ref() {
                for (idx, backend) in backends.iter().enumerate() {
                    if backend.healthy {
                        let key = idx as u32;
                        let value = BackendEntry {
                            ip: match backend.address.ip() {
                                IpAddr::V4(v4) => u32::from(v4),
                                IpAddr::V6(_) => return Err(XdpError::InvalidConfig("IPv6 not yet supported".into())),
                            },
                            port: backend.address.port(),
                            weight: backend.weight,
                        };
                        map.set(&key.to_be_bytes(), value)?;
                    }
                }
            }
            Ok(())
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
    
    /// Select backend for a packet (userspace fallback)
    pub fn select_backend(&self, src_ip: u32, src_port: u16, dst_port: u16, protocol: u8) -> Option<Backend> {
        let backends = self.backends.lock();
        let healthy: Vec<_> = backends.iter()
            .filter(|b| b.healthy && b.connections < b.max_connections)
            .collect();
        
        if healthy.is_empty() {
            return None;
        }
        
        let hash = self.hash_packet(src_ip, src_port, dst_port, protocol);
        
        match self.algorithm {
            BalancingAlgorithm::RoundRobin => {
                let idx = (hash as usize) % healthy.len();
                Some(healthy[idx].clone())
            }
            BalancingAlgorithm::LeastConnections => {
                healthy.iter().min_by_key(|b| b.connections).cloned()
            }
            BalancingAlgorithm::SourceIpHash => {
                let idx = (src_ip as usize) % healthy.len();
                Some(healthy[idx].clone())
            }
            BalancingAlgorithm::FiveTupleHash => {
                let idx = (hash as usize) % healthy.len();
                Some(healthy[idx].clone())
            }
            BalancingAlgorithm::ConsistentHash => {
                // Simplified: use source IP hash
                let idx = (src_ip as usize) % healthy.len();
                Some(healthy[idx].clone())
            }
        }
    }
    
    fn hash_packet(&self, src_ip: u32, src_port: u16, dst_port: u16, protocol: u8) -> u32 {
        // Simple hash combining 5-tuple
        let mut hash = src_ip.wrapping_add(src_port as u32);
        hash = hash.wrapping_mul(31).wrapping_add(dst_port as u32);
        hash = hash.wrapping_mul(31).wrapping_add(protocol as u32);
        hash
    }
    
    /// Record connection for backend
    pub fn record_connection(&self, backend_addr: SocketAddr, delta: i64) {
        let mut backends = self.backends.lock();
        if let Some(backend) = backends.iter_mut().find(|b| b.address == backend_addr) {
            if delta > 0 {
                backend.connections = backend.connections.saturating_add(delta as u64);
            } else {
                backend.connections = backend.connections.saturating_sub((-delta) as u64);
            }
        }
    }
    
    /// Get all backends
    pub fn backends(&self) -> Vec<Backend> {
        self.backends.lock().clone()
    }
    
    /// Get healthy backend count
    pub fn healthy_count(&self) -> usize {
        self.backends.lock().iter().filter(|b| b.healthy).count()
    }
    
    /// Perform health check
    pub fn health_check(&self) -> Result<()> {
        // This would typically run in a background task
        // For now, just update the timestamp
        *self.last_health_check.lock() = std::time::Instant::now();
        Ok(())
    }
    
    /// Set health check interval
    pub fn set_health_check_interval(&self, interval: std::time::Duration) {
        self.health_check_interval = interval;
    }
}

/// Backend entry for BPF map
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct BackendEntry {
    pub ip: u32,
    pub port: u16,
    pub weight: u32,
    pub _pad: u16,
}

impl Default for BackendEntry {
    fn default() -> Self {
        Self {
            ip: 0,
            port: 0,
            weight: 1,
            _pad: 0,
        }
    }
}

/// Load balancer statistics
#[derive(Debug, Clone, Default)]
pub struct LoadBalancerStats {
    pub total_requests: u64,
    pub successful_requests: u64,
    pub failed_requests: u64,
    pub active_connections: u64,
    pub backend_stats: Vec<BackendStats>,
}

#[derive(Debug, Clone)]
pub struct BackendStats {
    pub address: SocketAddr,
    pub requests: u64,
    pub errors: u64,
    pub active_connections: u64,
    pub avg_latency_ms: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_backend() {
        let backend = Backend::new("10.0.0.1:8080".parse().unwrap())
            .with_weight(10)
            .with_max_connections(5000);
        assert_eq!(backend.weight, 10);
        assert_eq!(backend.max_connections, 5000);
        assert!(backend.healthy);
    }
    
    #[test]
    fn test_balancing_algorithm() {
        assert_eq!(BalancingAlgorithm::RoundRobin, BalancingAlgorithm::RoundRobin);
        assert_ne!(BalancingAlgorithm::RoundRobin, BalancingAlgorithm::LeastConnections);
    }
}