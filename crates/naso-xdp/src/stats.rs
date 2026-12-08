//! Statistics collection for XDP/AF_XDP

use crate::config::XdpConfig;
use crate::socket::{AfXdpSocket, SocketStats};
use crate::load_balancer::LoadBalancerStats;
use crate::tls_offload::TlsOffloadStats;
use crate::congestion::CongestionStats;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// XDP statistics collector
pub struct StatsCollector {
    sockets: Mutex<HashMap<u32, Arc<AfXdpSocket>>>,
    interval: Duration,
    running: Mutex<bool>,
}

impl StatsCollector {
    /// Create a new stats collector
    pub fn new(interval_ms: u64) -> Self {
        Self {
            sockets: Mutex::new(HashMap::new()),
            interval: Duration::from_millis(interval_ms),
            running: Mutex::new(false),
        }
    }
    
    /// Register a socket for stats collection
    pub fn register_socket(&self, queue_id: u32, socket: Arc<AfXdpSocket>) {
        self.sockets.lock().insert(queue_id, socket);
    }
    
    /// Unregister a socket
    pub fn unregister_socket(&self, queue_id: u32) {
        self.sockets.lock().remove(&queue_id);
    }
    
    /// Collect stats from all registered sockets
    pub fn collect(&self) -> Vec<PortSnapshot> {
        let mut snapshots = Vec::new();
        for (queue_id, socket) in self.sockets.lock().iter() {
            let stats = socket.stats();
            snapshots.push(PortSnapshot {
                queue_id: *queue_id,
                timestamp: Instant::now(),
                rx_packets: stats.rx_packets,
                rx_bytes: stats.rx_bytes,
                tx_packets: stats.tx_packets,
                tx_bytes: stats.tx_bytes,
                rx_drops: stats.rx_drops,
                tx_drops: stats.tx_drops,
                rx_errors: stats.rx_errors,
                tx_errors: stats.tx_errors,
                rx_pps: 0.0,
                tx_pps: 0.0,
                rx_bps: 0.0,
                tx_bps: 0.0,
            });
        }
        snapshots
    }
    
    /// Get stats for a specific queue
    pub fn get_queue_stats(&self, queue_id: u32) -> Option<PortSnapshot> {
        self.sockets.lock().get(&queue_id).map(|socket| {
            let stats = socket.stats();
            PortSnapshot {
                queue_id,
                timestamp: Instant::now(),
                rx_packets: stats.rx_packets,
                rx_bytes: stats.rx_bytes,
                tx_packets: stats.tx_packets,
                tx_bytes: stats.tx_bytes,
                rx_drops: stats.rx_drops,
                tx_drops: stats.tx_drops,
                rx_errors: stats.rx_errors,
                tx_errors: stats.tx_errors,
                rx_pps: 0.0,
                tx_pps: 0.0,
                rx_bps: 0.0,
                tx_bps: 0.0,
            }
        })
    }
    
    /// Get all tracked queue IDs
    pub fn tracked_queues(&self) -> Vec<u32> {
        self.sockets.lock().keys().copied().collect()
    }
    
    /// Set collection interval
    pub fn set_interval(&mut self, interval_ms: u64) {
        self.interval = Duration::from_millis(interval_ms);
    }
    
    /// Get collection interval
    pub fn interval(&self) -> Duration {
        self.interval
    }
}

/// Snapshot of queue statistics at a point in time
#[derive(Debug, Clone)]
pub struct PortSnapshot {
    pub queue_id: u32,
    pub timestamp: Instant,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_drops: u64,
    pub tx_drops: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
    pub rx_pps: f64,
    pub tx_pps: f64,
    pub rx_bps: f64,
    pub tx_bps: f64,
}

impl PortSnapshot {
    /// Get RX throughput in Gbps
    pub fn rx_gbps(&self) -> f64 {
        self.rx_bps * 8.0 / 1_000_000_000.0
    }
    
    /// Get TX throughput in Gbps
    pub fn tx_gbps(&self) -> f64 {
        self.tx_bps * 8.0 / 1_000_000_000.0
    }
    
    /// Get total throughput in Gbps
    pub fn total_gbps(&self) -> f64 {
        self.rx_gbps() + self.tx_gbps()
    }
    
    /// Get packet drop rate
    pub fn drop_rate(&self) -> f64 {
        let total_rx = self.rx_packets + self.rx_drops;
        if total_rx > 0 {
            self.rx_drops as f64 / total_rx as f64
        } else {
            0.0
        }
    }
    
    /// Get error rate
    pub fn error_rate(&self) -> f64 {
        let total = self.rx_packets + self.tx_packets;
        if total > 0 {
            (self.rx_errors + self.tx_errors) as f64 / total as f64
        } else {
            0.0
        }
    }
}

/// Global statistics aggregator
pub struct StatsAggregator {
    collectors: Mutex<HashMap<String, Arc<StatsCollector>>>,
}

impl StatsAggregator {
    /// Create a new aggregator
    pub fn new() -> Self {
        Self {
            collectors: Mutex::new(HashMap::new()),
        }
    }
    
    /// Register a stats collector
    pub fn register(&self, name: String, collector: Arc<StatsCollector>) {
        self.collectors.lock().insert(name, collector);
    }
    
    /// Get a collector by name
    pub fn get(&self, name: &str) -> Option<Arc<StatsCollector>> {
        self.collectors.lock().get(name).cloned()
    }
    
    /// Collect stats from all collectors
    pub fn collect_all(&self) -> HashMap<String, Vec<PortSnapshot>> {
        let mut result = HashMap::new();
        for (name, collector) in self.collectors.lock().iter() {
            result.insert(name.clone(), collector.collect());
        }
        result
    }
    
    /// List all collector names
    pub fn list(&self) -> Vec<String> {
        self.collectors.lock().keys().cloned().collect()
    }
}

impl Default for StatsAggregator {
    fn default() -> Self {
        Self::new()
    }
}

/// Global XDP statistics
#[derive(Debug, Clone)]
pub struct GlobalStats {
    pub timestamp: Instant,
    pub queues: Vec<PortSnapshot>,
    pub load_balancer: Option<LoadBalancerStats>,
    pub tls_offload: Option<TlsOffloadStats>,
    pub congestion: Option<CongestionStats>,
    pub umem: Option<UmemStats>,
}

impl GlobalStats {
    /// Calculate aggregate RX throughput
    pub fn total_rx_gbps(&self) -> f64 {
        self.queues.iter().map(|q| q.rx_gbps()).sum()
    }
    
    /// Calculate aggregate TX throughput
    pub fn total_tx_gbps(&self) -> f64 {
        self.queues.iter().map(|q| q.tx_gbps()).sum()
    }
    
    /// Calculate aggregate packet rate
    pub fn total_pps(&self) -> f64 {
        self.queues.iter().map(|q| q.rx_pps + q.tx_pps).sum()
    }
}

/// UMEM statistics
#[derive(Debug, Clone)]
pub struct UmemStats {
    pub frame_size: u32,
    pub frame_count: u32,
    pub allocated_frames: u32,
    pub free_frames: u32,
    pub fill_ring_producer: u32,
    pub fill_ring_consumer: u32,
    pub comp_ring_producer: u32,
    pub comp_ring_consumer: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_port_snapshot_rates() {
        let snapshot = PortSnapshot {
            queue_id: 0,
            timestamp: Instant::now(),
            rx_packets: 1_000_000,
            rx_bytes: 1_000_000_000,
            tx_packets: 500_000,
            tx_bytes: 500_000_000,
            rx_drops: 100,
            tx_drops: 50,
            rx_errors: 10,
            tx_errors: 5,
            rx_pps: 100_000.0,
            tx_pps: 50_000.0,
            rx_bps: 100_000_000.0,
            tx_bps: 50_000_000.0,
        };
        
        assert_eq!(snapshot.rx_gbps(), 0.8);
        assert_eq!(snapshot.tx_gbps(), 0.4);
        assert!((snapshot.drop_rate() - 0.0001).abs() < 0.00001);
    }
}