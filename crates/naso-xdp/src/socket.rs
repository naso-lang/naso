//! AF_XDP Socket implementation for zero-copy packet I/O

use crate::config::{SocketConfig, DEFAULT_QUEUE_SIZE};
use crate::error::{XdpError, Result};
use crate::umem::{Umem, FillDesc, CompDesc};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::os::unix::io::{AsRawFd, RawFd};
use std::ptr;
use std::sync::Arc;

#[cfg(feature = "af-xdp")]
use ayaka::{AfXdpSocket as AyakaSocket, SocketConfig as AyakaSocketConfig, Umem as AyakaUmem};
#[cfg(feature = "af-xdp")]
use libc::{poll, pollfd, POLLIN, POLLOUT};

/// AF_XDP Socket for zero-copy packet I/O
pub struct AfXdpSocket {
    #[cfg(feature = "af-xdp")]
    socket: Option<AyakaSocket>,
    #[cfg(not(feature = "af-xdp"))]
    socket: Option<()>,
    config: SocketConfig,
    umem: Arc<Umem>,
    queue_id: u32,
    bound: Mutex<bool>,
    /// RX packet queue (for async integration)
    rx_queue: Mutex<VecDeque<RxPacket>>,
    /// TX packet queue
    tx_queue: Mutex<VecDeque<TxPacket>>,
    /// Statistics
    stats: Mutex<SocketStats>,
}

unsafe impl Send for AfXdpSocket {}
unsafe impl Sync for AfXdpSocket {}

/// Received packet
#[derive(Debug)]
pub struct RxPacket {
    pub frame: u32,
    pub len: u32,
    pub data: *mut std::ffi::c_void,
}

/// Packet to transmit
#[derive(Debug)]
pub struct TxPacket {
    pub frame: u32,
    pub len: u32,
    pub data: *mut std::ffi::c_void,
}

/// Socket statistics
#[derive(Debug, Clone, Default)]
pub struct SocketStats {
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_drops: u64,
    pub tx_drops: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
}

impl AfXdpSocket {
    /// Create a new AF_XDP socket
    pub fn new(umem: Arc<Umem>, queue_id: u32) -> Result<Self> {
        let config = SocketConfig::default();
        Self::with_config(umem, queue_id, config)
    }
    
    /// Create with custom configuration
    pub fn with_config(umem: Arc<Umem>, queue_id: u32, config: SocketConfig) -> Result<Self> {
        #[cfg(feature = "af-xdp")]
        {
            // Create ayaka UMEM
            let ayaka_umem = AyakaUmem::new(
                umem.area().size,
                umem.config().frame_size,
                umem.config().frame_count,
                umem.config().headroom,
                umem.fd().unwrap_or(-1),
            ).map_err(|e| XdpError::UmemCreationFailed(format!("Ayaka UMEM failed: {}", e)))?;
            
            let mut socket_config = AyakaSocketConfig::default();
            socket_config.if_name = "eth0".to_string(); // Will be set on bind
            socket_config.queue_id = queue_id;
            socket_config.rx_size = config.rx_queue_size;
            socket_config.tx_size = config.tx_queue_size;
            socket_config.flags = config.flags;
            
            let socket = AyakaSocket::new(ayaka_umem, socket_config)
                .map_err(|e| XdpError::SocketCreationFailed(format!("Ayaka socket failed: {}", e)))?;
            
            Ok(AfXdpSocket {
                socket: Some(socket),
                config,
                umem,
                queue_id,
                bound: Mutex::new(false),
                rx_queue: Mutex::new(VecDeque::new()),
                tx_queue: Mutex::new(VecDeque::new()),
                stats: Mutex::new(SocketStats::default()),
            })
        }
        
        #[cfg(not(feature = "af-xdp"))]
        {
            Err(XdpError::AfXdpNotAvailable("af-xdp feature required".into()))
        }
    }
    
    /// Bind socket to interface and queue
    pub fn bind(&self, interface: &str, queue_id: u32, xdp_flags: u32) -> Result<()> {
        #[cfg(feature = "af-xdp")]
        {
            let mut bound = self.bound.lock();
            if *bound {
                return Err(XdpError::SocketCreationFailed("Already bound".into()));
            }
            
            if let Some(socket) = &self.socket {
                socket.bind(interface, queue_id, xdp_flags)
                    .map_err(|e| XdpError::SocketBindFailed(queue_id, format!("Bind failed: {}", e)))?;
            }
            
            *bound = true;
            Ok(())
        }
        
        #[cfg(not(feature = "af-xdp"))]
        {
            Err(XdpError::AfXdpNotAvailable("af-xdp feature required".into()))
        }
    }
    
    /// Get socket file descriptor
    pub fn fd(&self) -> Option<RawFd> {
        #[cfg(feature = "af-xdp")]
        {
            self.socket.as_ref().map(|s| s.as_raw_fd())
        }
        #[cfg(not(feature = "af-xdp"))]
        {
            None
        }
    }
    
    /// Get queue ID
    pub fn queue_id(&self) -> u32 {
        self.queue_id
    }
    
    /// Check if bound
    pub fn is_bound(&self) -> bool {
        *self.bound.lock()
    }
    
    /// Get UMEM
    pub fn umem(&self) -> &Arc<Umem> {
        &self.umem
    }
    
    /// Get configuration
    pub fn config(&self) -> &SocketConfig {
        &self.config
    }
    
    /// Receive packets (polling)
    pub fn recv(&self, max_packets: usize) -> Result<Vec<RxPacket>> {
        #[cfg(feature = "af-xdp")]
        {
            if let Some(socket) = &self.socket {
                let mut packets = Vec::with_capacity(max_packets);
                
                // Get RX descriptors from kernel
                let rx_descs = socket.rx(max_packets)
                    .map_err(|e| XdpError::SocketCreationFailed(format!("RX failed: {}", e)))?;
                
                for desc in rx_descs {
                    let frame = self.umem.area().index_of(desc.addr as *mut _)
                        .ok_or(XdpError::InvalidConfig("Invalid frame address".into()))?;
                    
                    packets.push(RxPacket {
                        frame,
                        len: desc.len,
                        data: self.umem.frame_data_ptr(frame),
                    });
                }
                
                *self.stats.lock() = SocketStats {
                    rx_packets: self.stats.lock().rx_packets + packets.len() as u64,
                    rx_bytes: self.stats.lock().rx_bytes + packets.iter().map(|p| p.len as u64).sum::<u64>(),
                    ..*self.stats.lock()
                };
                
                Ok(packets)
            } else {
                Err(XdpError::SocketNotBound(self.queue_id))
            }
        }
        
        #[cfg(not(feature = "af-xdp"))]
        {
            Err(XdpError::AfXdpNotAvailable("af-xdp feature required".into()))
        }
    }
    
    /// Transmit packets
    pub fn send(&self, packets: &mut [TxPacket]) -> Result<u32> {
        #[cfg(feature = "af-xdp")]
        {
            if let Some(socket) = &self.socket {
                let mut tx_descs = Vec::with_capacity(packets.len());
                
                for pkt in packets {
                    tx_descs.push(ayaka::TxDesc {
                        addr: self.umem.frame_ptr(pkt.frame) as u64,
                        len: pkt.len,
                    });
                }
                
                let sent = socket.tx(&tx_descs)
                    .map_err(|e| XdpError::SocketCreationFailed(format!("TX failed: {}", e)))?;
                
                // Free sent frames
                for pkt in packets.iter().take(sent as usize) {
                    let _ = self.umem.free_frame(pkt.frame);
                }
                
                *self.stats.lock() = SocketStats {
                    tx_packets: self.stats.lock().tx_packets + sent as u64,
                    tx_bytes: self.stats.lock().tx_bytes + packets.iter().take(sent as usize).map(|p| p.len as u64).sum::<u64>(),
                    ..*self.stats.lock()
                };
                
                Ok(sent)
            } else {
                Err(XdpError::SocketNotBound(self.queue_id))
            }
        }
        
        #[cfg(not(feature = "af-xdp"))]
        {
            Err(XdpError::AfXdpNotAvailable("af-xdp feature required".into()))
        }
    }
    
    /// Poll for RX/TX completion
    pub fn poll(&self, timeout_ms: i32) -> Result<bool> {
        #[cfg(feature = "af-xdp")]
        {
            let fd = self.fd().ok_or(XdpError::SocketNotBound(self.queue_id))?;
            
            let mut fds = [pollfd {
                fd,
                events: POLLIN | POLLOUT,
                revents: 0,
            }];
            
            let ret = unsafe { poll(fds.as_mut_ptr(), 1, timeout_ms) };
            if ret < 0 {
                return Err(XdpError::IoError(std::io::Error::last_os_error()));
            }
            
            Ok(ret > 0)
        }
        
        #[cfg(not(feature = "af-xdp"))]
        {
            Err(XdpError::AfXdpNotAvailable("af-xdp feature required".into()))
        }
    }
    
    /// Get statistics
    pub fn stats(&self) -> SocketStats {
        *self.stats.lock()
    }
    
    /// Reset statistics
    pub fn reset_stats(&self) {
        *self.stats.lock() = SocketStats::default();
    }
    
    /// Get fill ring producer
    pub fn fill_producer(&self) -> u32 {
        self.umem.fill_producer()
    }
    
    /// Get completion ring consumer
    pub fn comp_consumer(&self) -> u32 {
        self.umem.comp_consumer()
    }
}

/// RX Queue for async processing
pub struct RxQueue {
    socket: Arc<AfXdpSocket>,
    queue_id: u32,
}

impl RxQueue {
    pub fn new(socket: Arc<AfXdpSocket>, queue_id: u32) -> Self {
        Self { socket, queue_id }
    }
    
    pub fn recv(&self, max_packets: usize) -> Result<Vec<RxPacket>> {
        self.socket.recv(max_packets)
    }
    
    pub fn poll(&self, timeout_ms: i32) -> Result<bool> {
        self.socket.poll(timeout_ms)
    }
}

/// TX Queue for async processing
pub struct TxQueue {
    socket: Arc<AfXdpSocket>,
    queue_id: u32,
}

impl TxQueue {
    pub fn new(socket: Arc<AfXdpSocket>, queue_id: u32) -> Self {
        Self { socket, queue_id }
    }
    
    pub fn send(&self, packets: &mut [TxPacket]) -> Result<u32> {
        self.socket.send(packets)
    }
    
    pub fn poll(&self, timeout_ms: i32) -> Result<bool> {
        self.socket.poll(timeout_ms)
    }
}

/// Socket builder for convenient construction
pub struct SocketBuilder {
    config: SocketConfig,
}

impl SocketBuilder {
    pub fn new() -> Self {
        Self {
            config: SocketConfig::default(),
        }
    }
    
    pub fn rx_queue_size(mut self, size: u32) -> Self {
        self.config.rx_queue_size = size;
        self
    }
    
    pub fn tx_queue_size(mut self, size: u32) -> Self {
        self.config.tx_queue_size = size;
        self
    }
    
    pub fn busy_poll(mut self, enabled: bool) -> Self {
        self.config.busy_poll = enabled;
        self
    }
    
    pub fn busy_poll_budget(mut self, budget: u32) -> Self {
        self.config.busy_poll_budget = budget;
        self
    }
    
    pub fn zero_copy(mut self, enabled: bool) -> Self {
        self.config.zero_copy = enabled;
        self
    }
    
    pub fn copy_mode(mut self, enabled: bool) -> Self {
        self.config.copy_mode = enabled;
        self
    }
    
    pub fn build(self, umem: Arc<Umem>, queue_id: u32) -> Result<AfXdpSocket> {
        AfXdpSocket::with_config(umem, queue_id, self.config)
    }
}

impl Default for SocketBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_socket_config_default() {
        let config = SocketConfig::default();
        assert_eq!(config.rx_queue_size, DEFAULT_QUEUE_SIZE);
        assert_eq!(config.tx_queue_size, DEFAULT_QUEUE_SIZE);
        assert!(!config.busy_poll);
        assert!(config.zero_copy);
    }
    
    #[test]
    fn test_socket_builder() {
        let builder = SocketBuilder::new()
            .rx_queue_size(2048)
            .tx_queue_size(2048)
            .zero_copy(true);
        assert_eq!(builder.config.rx_queue_size, 2048);
        assert_eq!(builder.config.tx_queue_size, 2048);
        assert!(builder.config.zero_copy);
    }
}