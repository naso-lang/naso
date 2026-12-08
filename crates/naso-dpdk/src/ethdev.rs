//! Ethernet device (ethdev) operations for DPDK

use crate::config::{PortConfig, QueueConfig, RxQueueConfig, TxQueueConfig, DEFAULT_DESC_COUNT};
use crate::error::{DpdkError, Result};
use crate::mempool::Mempool;
use crate::packet::Packet;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::Arc;

#[cfg(feature = "dpdk")]
use dpdk_sys;

/// Port identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PortId(pub u16);

impl From<u16> for PortId {
    fn from(id: u16) -> Self {
        PortId(id)
    }
}

impl From<PortId> for u16 {
    fn from(id: PortId) -> Self {
        id.0
    }
}

/// Port representation
pub struct Port {
    id: PortId,
    config: PortConfig,
    mempool: Arc<Mempool>,
    rx_queues: Mutex<Vec<RxQueue>>,
    tx_queues: Mutex<Vec<TxQueue>>,
    started: Mutex<bool>,
}

impl Port {
    /// Get port ID
    pub fn id(&self) -> PortId {
        self.id
    }
    
    /// Get port configuration
    pub fn config(&self) -> &PortConfig {
        &self.config
    }
    
    /// Get mempool
    pub fn mempool(&self) -> &Arc<Mempool> {
        &self.mempool
    }
    
    /// Get RX queue count
    pub fn rx_queue_count(&self) -> usize {
        self.rx_queues.lock().len()
    }
    
    /// Get TX queue count
    pub fn tx_queue_count(&self) -> usize {
        self.tx_queues.lock().len()
    }
    
    /// Check if port is started
    pub fn is_started(&self) -> bool {
        *self.started.lock()
    }
    
    /// Get RX queue by index
    pub fn rx_queue(&self, queue_id: u16) -> Option<RxQueue> {
        self.rx_queues.lock().get(queue_id as usize).cloned()
    }
    
    /// Get TX queue by index
    pub fn tx_queue(&self, queue_id: u16) -> Option<TxQueue> {
        self.tx_queues.lock().get(queue_id as usize).cloned()
    }
}

/// RX queue
#[derive(Clone)]
pub struct RxQueue {
    port_id: PortId,
    queue_id: u16,
    #[cfg(feature = "dpdk")]
    ptr: *mut dpdk_sys::rte_eth_rx_queue,
}

impl RxQueue {
    pub fn new(port_id: PortId, queue_id: u16) -> Self {
        Self {
            port_id,
            queue_id,
            #[cfg(feature = "dpdk")]
            ptr: std::ptr::null_mut(),
        }
    }
    
    /// Get port ID
    pub fn port_id(&self) -> PortId {
        self.port_id
    }
    
    /// Get queue ID
    pub fn queue_id(&self) -> u16 {
        self.queue_id
    }
    
    /// Receive burst of packets
    #[cfg(feature = "dpdk")]
    pub fn rx_burst(&self, packets: &mut [Packet]) -> Result<u16> {
        let count = packets.len().min(u16::MAX as usize) as u16;
        let mut rx_pkts: Vec<*mut dpdk_sys::rte_mbuf> = vec![std::ptr::null_mut(); count as usize];
        
        let nb_rx = unsafe {
            dpdk_sys::rte_eth_rx_burst(
                self.port_id.0,
                self.queue_id,
                rx_pkts.as_mut_ptr(),
                count,
            )
        };
        
        for (i, &ptr) in rx_pkts.iter().enumerate().take(nb_rx as usize) {
            if !ptr.is_null() {
                packets[i] = Packet::from_raw(ptr);
            }
        }
        
        Ok(nb_rx)
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn rx_burst(&self, _packets: &mut [Packet]) -> Result<u16> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
}

/// TX queue
#[derive(Clone)]
pub struct TxQueue {
    port_id: PortId,
    queue_id: u16,
    #[cfg(feature = "dpdk")]
    ptr: *mut dpdk_sys::rte_eth_tx_queue,
}

impl TxQueue {
    pub fn new(port_id: PortId, queue_id: u16) -> Self {
        Self {
            port_id,
            queue_id,
            #[cfg(feature = "dpdk")]
            ptr: std::ptr::null_mut(),
        }
    }
    
    /// Get port ID
    pub fn port_id(&self) -> PortId {
        self.port_id
    }
    
    /// Get queue ID
    pub fn queue_id(&self) -> u16 {
        self.queue_id
    }
    
    /// Transmit burst of packets
    #[cfg(feature = "dpdk")]
    pub fn tx_burst(&self, packets: &mut [Packet]) -> Result<u16> {
        let count = packets.len().min(u16::MAX as usize) as u16;
        let mut tx_pkts: Vec<*mut dpdk_sys::rte_mbuf> = packets.iter().map(|p| p.as_ptr()).collect();
        
        let nb_tx = unsafe {
            dpdk_sys::rte_eth_tx_burst(
                self.port_id.0,
                self.queue_id,
                tx_pkts.as_mut_ptr(),
                count,
            )
        };
        
        // Free packets that were transmitted
        for i in 0..nb_tx as usize {
            unsafe { dpdk_sys::rte_pktmbuf_free(tx_pkts[i]) };
        }
        
        // Return packets that weren't transmitted
        if nb_tx < count {
            let remaining = packets.split_off(nb_tx as usize);
            // Caller must handle remaining packets
        }
        
        Ok(nb_tx)
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn tx_burst(&self, _packets: &mut [Packet]) -> Result<u16> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
}

/// Ethdev manager for port operations
pub struct Ethdev {
    ports: Mutex<HashMap<PortId, Arc<Port>>>,
}

impl Ethdev {
    /// Create a new ethdev manager
    pub fn new() -> Self {
        Self {
            ports: Mutex::new(HashMap::new()),
        }
    }
    
    /// Get number of available ports
    #[cfg(feature = "dpdk")]
    pub fn count_available() -> u16 {
        unsafe { dpdk_sys::rte_eth_dev_count_avail() }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn count_available() -> u16 {
        0
    }
    
    /// Check if port is available
    #[cfg(feature = "dpdk")]
    pub fn is_port_available(port_id: PortId) -> bool {
        let count = Self::count_available();
        port_id.0 < count
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn is_port_available(_port_id: PortId) -> bool {
        false
    }
    
    /// Setup a port with the given configuration
    pub fn setup_port(&self, port_id: PortId, config: PortConfig, mempool: Arc<Mempool>) -> Result<Arc<Port>> {
        if !Self::is_port_available(port_id) {
            return Err(DpdkError::PortNotFound(port_id.0));
        }
        
        // Check if already configured
        if self.ports.lock().contains_key(&port_id) {
            return Err(DpdkError::PortAlreadyConfigured(port_id.0));
        }
        
        #[cfg(feature = "dpdk")]
        {
            // Configure port
            let mut port_conf: dpdk_sys::rte_eth_conf = unsafe { std::mem::zeroed() };
            
            // RX mode
            port_conf.rxmode.mtu = config.mtu as u32;
            port_conf.rxmode.offloads = 0;
            if config.rx_checksum_offload {
                port_conf.rxmode.offloads |= dpdk_sys::RTE_ETH_RX_OFFLOAD_CHECKSUM as u64;
            }
            if config.lro_offload {
                port_conf.rxmode.offloads |= dpdk_sys::RTE_ETH_RX_OFFLOAD_TCP_LRO as u64;
            }
            
            // TX mode
            port_conf.txmode.offloads = 0;
            if config.tx_checksum_offload {
                port_conf.txmode.offloads |= dpdk_sys::RTE_ETH_TX_OFFLOAD_MBUF_FAST_FREE as u64;
            }
            if config.tso_offload {
                port_conf.txmode.offloads |= dpdk_sys::RTE_ETH_TX_OFFLOAD_TCP_TSO as u64;
            }
            
            // RSS
            if config.rss_hf != 0 {
                port_conf.rx_adv_conf.rss_conf.rss_hf = config.rss_hf;
                if let Some(key) = &config.rss_key {
                    port_conf.rx_adv_conf.rss_conf.rss_key_len = key.len() as u8;
                    port_conf.rx_adv_conf.rss_conf.rss_key = key.as_ptr() as *mut u8;
                }
            }
            
            let ret = unsafe {
                dpdk_sys::rte_eth_dev_configure(
                    port_id.0,
                    config.rx_queues,
                    config.tx_queues,
                    &port_conf as *const _,
                )
            };
            
            if ret < 0 {
                return Err(DpdkError::QueueSetupFailed(port_id.0, 0, format!("dev_configure failed: {}", ret)));
            }
            
            // Setup RX queues
            let mut rx_queues = Vec::new();
            for q in 0..config.rx_queues {
                let mut rx_conf: dpdk_sys::rte_eth_rxconf = unsafe { std::mem::zeroed() };
                rx_conf.offloads = port_conf.rxmode.offloads;
                
                let ret = unsafe {
                    dpdk_sys::rte_eth_rx_queue_setup(
                        port_id.0,
                        q,
                        config.rx_desc_count,
                        mempool.config().socket_id as u32,
                        &rx_conf as *const _,
                        mempool.as_ptr(),
                    )
                };
                
                if ret < 0 {
                    return Err(DpdkError::QueueSetupFailed(port_id.0, q, format!("rx_queue_setup failed: {}", ret)));
                }
                
                rx_queues.push(RxQueue::new(port_id, q));
            }
            
            // Setup TX queues
            let mut tx_queues = Vec::new();
            for q in 0..config.tx_queues {
                let mut tx_conf: dpdk_sys::rte_eth_txconf = unsafe { std::mem::zeroed() };
                tx_conf.offloads = port_conf.txmode.offloads;
                tx_conf.tx_free_thresh = 32;
                tx_conf.tx_rs_thresh = 32;
                
                let ret = unsafe {
                    dpdk_sys::rte_eth_tx_queue_setup(
                        port_id.0,
                        q,
                        config.tx_desc_count,
                        mempool.config().socket_id as u32,
                        &tx_conf as *const _,
                    )
                };
                
                if ret < 0 {
                    return Err(DpdkError::QueueSetupFailed(port_id.0, q, format!("tx_queue_setup failed: {}", ret)));
                }
                
                tx_queues.push(TxQueue::new(port_id, q));
            }
            
            // Set promiscuous mode
            if config.promiscuous {
                unsafe { dpdk_sys::rte_eth_promiscuous_enable(port_id.0) };
            }
            
            // Set all multicast
            if config.all_multicast {
                unsafe { dpdk_sys::rte_eth_allmulticast_enable(port_id.0) };
            }
            
            // Create port object
            let port = Arc::new(Port {
                id: port_id,
                config,
                mempool: mempool.clone(),
                rx_queues: Mutex::new(rx_queues),
                tx_queues: Mutex::new(tx_queues),
                started: Mutex::new(false),
            });
            
            self.ports.lock().insert(port_id, port.clone());
            Ok(port)
        }
        
        #[cfg(not(feature = "dpdk"))]
        {
            Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
        }
    }
    
    /// Start a port
    pub fn start_port(&self, port_id: PortId) -> Result<()> {
        #[cfg(feature = "dpdk")]
        {
            let port = self.ports.lock().get(&port_id).cloned()
                .ok_or(DpdkError::PortNotFound(port_id.0))?;
            
            let ret = unsafe { dpdk_sys::rte_eth_dev_start(port_id.0) };
            if ret < 0 {
                return Err(DpdkError::PortStartFailed(port_id.0, format!("dev_start failed: {}", ret)));
            }
            
            *port.started.lock() = true;
            Ok(())
        }
        
        #[cfg(not(feature = "dpdk"))]
        {
            Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
        }
    }
    
    /// Stop a port
    pub fn stop_port(&self, port_id: PortId) -> Result<()> {
        #[cfg(feature = "dpdk")]
        {
            let port = self.ports.lock().get(&port_id).cloned()
                .ok_or(DpdkError::PortNotFound(port_id.0))?;
            
            let ret = unsafe { dpdk_sys::rte_eth_dev_stop(port_id.0) };
            if ret < 0 {
                return Err(DpdkError::PortStopFailed(port_id.0, format!("dev_stop failed: {}", ret)));
            }
            
            *port.started.lock() = false;
            Ok(())
        }
        
        #[cfg(not(feature = "dpdk"))]
        {
            Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
        }
    }
    
    /// Close a port
    pub fn close_port(&self, port_id: PortId) -> Result<()> {
        #[cfg(feature = "dpdk")]
        {
            self.stop_port(port_id)?;
            unsafe { dpdk_sys::rte_eth_dev_close(port_id.0) };
            self.ports.lock().remove(&port_id);
            Ok(())
        }
        
        #[cfg(not(feature = "dpdk"))]
        {
            Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
        }
    }
    
    /// Get a port by ID
    pub fn get_port(&self, port_id: PortId) -> Option<Arc<Port>> {
        self.ports.lock().get(&port_id).cloned()
    }
    
    /// List all configured ports
    pub fn list_ports(&self) -> Vec<PortId> {
        self.ports.lock().keys().copied().collect()
    }
    
    /// Get link status
    #[cfg(feature = "dpdk")]
    pub fn link_status(&self, port_id: PortId) -> Result<LinkStatus> {
        let mut link: dpdk_sys::rte_eth_link = unsafe { std::mem::zeroed() };
        let ret = unsafe { dpdk_sys::rte_eth_link_get_nowait(port_id.0, &mut link as *mut _) };
        if ret < 0 {
            return Err(DpdkError::LinkStatusError(port_id.0, format!("link_get failed: {}", ret)));
        }
        
        Ok(LinkStatus {
            link_up: link.link_status != 0,
            link_speed: link.link_speed,
            link_duplex: link.link_duplex,
            link_autoneg: link.link_autoneg != 0,
        })
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn link_status(&self, _port_id: PortId) -> Result<LinkStatus> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Get port statistics
    #[cfg(feature = "dpdk")]
    pub fn port_stats(&self, port_id: PortId) -> Result<PortStats> {
        let mut stats: dpdk_sys::rte_eth_stats = unsafe { std::mem::zeroed() };
        let ret = unsafe { dpdk_sys::rte_eth_stats_get(port_id.0, &mut stats as *mut _) };
        if ret < 0 {
            return Err(DpdkError::StatsError(format!("stats_get failed: {}", ret)));
        }
        
        Ok(PortStats {
            ipackets: stats.ipackets,
            opackets: stats.opackets,
            ibytes: stats.ibytes,
            obytes: stats.obytes,
            imissed: stats.imissed,
            ierrors: stats.ierrors,
            oerrors: stats.oerrors,
            rx_nombuf: stats.rx_nombuf,
        })
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn port_stats(&self, _port_id: PortId) -> Result<PortStats> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
}

impl Default for Ethdev {
    fn default() -> Self {
        Self::new()
    }
}

/// Link status information
#[derive(Debug, Clone, Copy)]
pub struct LinkStatus {
    pub link_up: bool,
    pub link_speed: u32,
    pub link_duplex: u16,
    pub link_autoneg: bool,
}

/// Port statistics
#[derive(Debug, Clone, Copy)]
pub struct PortStats {
    pub ipackets: u64,
    pub opackets: u64,
    pub ibytes: u64,
    pub obytes: u64,
    pub imissed: u64,
    pub ierrors: u64,
    pub oerrors: u64,
    pub rx_nombuf: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_port_id() {
        let id = PortId(5);
        assert_eq!(u16::from(id), 5);
        assert_eq!(PortId::from(10), PortId(10));
    }
    
    #[test]
    fn test_link_status() {
        let status = LinkStatus {
            link_up: true,
            link_speed: 10000,
            link_duplex: 1,
            link_autoneg: true,
        };
        assert!(status.link_up);
        assert_eq!(status.link_speed, 10000);
    }
}