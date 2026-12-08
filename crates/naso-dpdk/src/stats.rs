//! Statistics collection for DPDK ports and components

pub use crate::ethdev::{LinkStatus, PortStats};
use crate::ethdev::{PortId};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "dpdk")]
use dpdk_sys;

/// Statistics collector for periodic stats gathering
pub struct StatsCollector {
    ports: Mutex<HashMap<PortId, Arc<PortStatsCollector>>>,
    interval: Duration,
    running: Mutex<bool>,
}

impl StatsCollector {
    /// Create a new stats collector
    pub fn new(interval_ms: u64) -> Self {
        Self {
            ports: Mutex::new(HashMap::new()),
            interval: Duration::from_millis(interval_ms),
            running: Mutex::new(false),
        }
    }
    
    /// Register a port for stats collection
    pub fn register_port(&self, port_id: PortId, ethdev: Arc<crate::ethdev::Ethdev>) {
        let collector = Arc::new(PortStatsCollector::new(port_id, ethdev));
        self.ports.lock().insert(port_id, collector);
    }
    
    /// Unregister a port
    pub fn unregister_port(&self, port_id: PortId) {
        self.ports.lock().remove(&port_id);
    }
    
    /// Collect stats for all registered ports
    pub fn collect(&self) -> Vec<PortSnapshot> {
        let mut snapshots = Vec::new();
        for (port_id, collector) in self.ports.lock().iter() {
            if let Some(snapshot) = collector.collect() {
                snapshots.push(snapshot);
            }
        }
        snapshots
    }
    
    /// Get stats for a specific port
    pub fn get_port_stats(&self, port_id: PortId) -> Option<PortSnapshot> {
        self.ports.lock().get(&port_id)?.collect()
    }
    
    /// Get all port IDs being tracked
    pub fn tracked_ports(&self) -> Vec<PortId> {
        self.ports.lock().keys().copied().collect()
    }
    
    /// Set collection interval
    pub fn set_interval(&self, interval_ms: u64) {
        self.interval = Duration::from_millis(interval_ms);
    }
    
    /// Get collection interval
    pub fn interval(&self) -> Duration {
        self.interval
    }
}

/// Per-port statistics collector
struct PortStatsCollector {
    port_id: PortId,
    ethdev: Arc<crate::ethdev::Ethdev>,
    last_stats: Mutex<Option<PortStats>>,
    last_timestamp: Mutex<Option<Instant>>,
    /// Cumulative counters
    total_rx_packets: Mutex<u64>,
    total_tx_packets: Mutex<u64>,
    total_rx_bytes: Mutex<u64>,
    total_tx_bytes: Mutex<u64>,
    total_rx_errors: Mutex<u64>,
    total_tx_errors: Mutex<u64>,
    total_rx_missed: Mutex<u64>,
    total_rx_nombuf: Mutex<u64>,
}

impl PortStatsCollector {
    fn new(port_id: PortId, ethdev: Arc<crate::ethdev::Ethdev>) -> Self {
        Self {
            port_id,
            ethdev,
            last_stats: Mutex::new(None),
            last_timestamp: Mutex::new(None),
            total_rx_packets: Mutex::new(0),
            total_tx_packets: Mutex::new(0),
            total_rx_bytes: Mutex::new(0),
            total_tx_bytes: Mutex::new(0),
            total_rx_errors: Mutex::new(0),
            total_tx_errors: Mutex::new(0),
            total_rx_missed: Mutex::new(0),
            total_rx_nombuf: Mutex::new(0),
        }
    }
    
    fn collect(&self) -> Option<PortSnapshot> {
        let stats = self.ethdev.port_stats(self.port_id).ok()?;
        let link = self.ethdev.link_status(self.port_id).ok();
        let now = Instant::now();
        
        let mut last_stats = self.last_stats.lock();
        let mut last_ts = self.last_timestamp.lock();
        
        let (rx_pps, tx_pps, rx_bps, tx_bps) = if let (Some(prev), Some(prev_ts)) = (last_stats.as_ref(), last_ts.as_ref()) {
            let elapsed = now.duration_since(*prev_ts).as_secs_f64();
            if elapsed > 0.0 {
                let rx_pps = (stats.ipackets - prev.ipackets) as f64 / elapsed;
                let tx_pps = (stats.opackets - prev.opackets) as f64 / elapsed;
                let rx_bps = (stats.ibytes - prev.ibytes) as f64 / elapsed;
                let tx_bps = (stats.obytes - prev.obytes) as f64 / elapsed;
                (rx_pps, tx_pps, rx_bps, tx_bps)
            } else {
                (0.0, 0.0, 0.0, 0.0)
            }
        } else {
            (0.0, 0.0, 0.0, 0.0)
        };
        
        // Update cumulative totals
        *self.total_rx_packets.lock() += stats.ipackets;
        *self.total_tx_packets.lock() += stats.opackets;
        *self.total_rx_bytes.lock() += stats.ibytes;
        *self.total_tx_bytes.lock() += stats.obytes;
        *self.total_rx_errors.lock() += stats.ierrors;
        *self.total_tx_errors.lock() += stats.oerrors;
        *self.total_rx_missed.lock() += stats.imissed;
        *self.total_rx_nombuf.lock() += stats.rx_nombuf;
        
        *last_stats = Some(stats);
        *last_ts = Some(now);
        
        Some(PortSnapshot {
            port_id: self.port_id,
            timestamp: now,
            stats,
            link,
            rx_pps,
            tx_pps,
            rx_bps,
            tx_bps,
            total_rx_packets: *self.total_rx_packets.lock(),
            total_tx_packets: *self.total_tx_packets.lock(),
            total_rx_bytes: *self.total_rx_bytes.lock(),
            total_tx_bytes: *self.total_tx_bytes.lock(),
            total_rx_errors: *self.total_rx_errors.lock(),
            total_tx_errors: *self.total_tx_errors.lock(),
            total_rx_missed: *self.total_rx_missed.lock(),
            total_rx_nombuf: *self.total_rx_nombuf.lock(),
        })
    }
}

/// Snapshot of port statistics at a point in time
#[derive(Debug, Clone)]
pub struct PortSnapshot {
    pub port_id: PortId,
    pub timestamp: Instant,
    pub stats: PortStats,
    pub link: Option<LinkStatus>,
    pub rx_pps: f64,
    pub tx_pps: f64,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub total_rx_packets: u64,
    pub total_tx_packets: u64,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub total_rx_errors: u64,
    pub total_tx_errors: u64,
    pub total_rx_missed: u64,
    pub total_rx_nombuf: u64,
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
    
    /// Get packet loss rate
    pub fn loss_rate(&self) -> f64 {
        if self.stats.ipackets + self.stats.imissed > 0 {
            self.stats.imissed as f64 / (self.stats.ipackets + self.stats.imissed) as f64
        } else {
            0.0
        }
    }
    
    /// Get error rate
    pub fn error_rate(&self) -> f64 {
        let total = self.stats.ipackets + self.stats.opackets;
        if total > 0 {
            (self.stats.ierrors + self.stats.oerrors) as f64 / total as f64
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

/// DPDK global statistics
#[derive(Debug, Clone)]
pub struct GlobalStats {
    pub timestamp: Instant,
    pub ports: Vec<PortSnapshot>,
    pub mempools: Vec<crate::mempool::MempoolStats>,
    pub rings: Vec<crate::ring::RingStats>,
}

impl GlobalStats {
    /// Calculate aggregate RX throughput
    pub fn total_rx_gbps(&self) -> f64 {
        self.ports.iter().map(|p| p.rx_gbps()).sum()
    }
    
    /// Calculate aggregate TX throughput
    pub fn total_tx_gbps(&self) -> f64 {
        self.ports.iter().map(|p| p.tx_gbps()).sum()
    }
    
    /// Calculate aggregate packet rate
    pub fn total_pps(&self) -> f64 {
        self.ports.iter().map(|p| p.rx_pps + p.tx_pps).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_port_snapshot_rates() {
        let snapshot = PortSnapshot {
            port_id: PortId(0),
            timestamp: Instant::now(),
            stats: PortStats {
                ipackets: 1_000_000,
                opackets: 500_000,
                ibytes: 1_000_000_000,
                obytes: 500_000_000,
                imissed: 100,
                ierrors: 10,
                oerrors: 5,
                rx_nombuf: 50,
            },
            link: None,
            rx_pps: 100_000.0,
            tx_pps: 50_000.0,
            rx_bps: 100_000_000.0,
            tx_bps: 50_000_000.0,
            total_rx_packets: 1_000_000,
            total_tx_packets: 500_000,
            total_rx_bytes: 1_000_000_000,
            total_tx_bytes: 500_000_000,
            total_rx_errors: 10,
            total_tx_errors: 5,
            total_rx_missed: 100,
            total_rx_nombuf: 50,
        };
        
        assert_eq!(snapshot.rx_gbps(), 0.8);
        assert_eq!(snapshot.tx_gbps(), 0.4);
        assert!((snapshot.loss_rate() - 0.0001).abs() < 0.00001);
    }
}