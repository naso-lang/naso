//! Async integration with Naso's work-stealing runtime

use crate::config::XdpConfig;
use crate::error::{XdpError, Result};
use crate::socket::{AfXdpSocket, RxPacket, TxPacket, RxQueue, TxQueue};
use crate::umem::Umem;
use crate::load_balancer::LoadBalancer;
use crate::tls_offload::TlsOffload;
use crate::congestion::CongestionControl;
use crate::stats::StatsCollector;
use parking_lot::Mutex;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// XDP runtime integrated with Naso async runtime
pub struct XdpRuntime {
    config: XdpConfig,
    umem: Arc<Umem>,
    sockets: Mutex<Vec<Arc<AfXdpSocket>>>,
    load_balancer: Mutex<Option<LoadBalancer>>,
    tls_offload: Mutex<Option<TlsOffload>>,
    congestion_control: Mutex<Option<CongestionControl>>,
    stats_collector: Mutex<Option<StatsCollector>>,
    worker_handles: Mutex<Vec<thread::JoinHandle<()>>>,
    shutdown: Arc<Mutex<bool>>,
    processor: Mutex<Option<Box<dyn PacketProcessor + Send + Sync>>>,
}

/// Trait for packet processing
pub trait PacketProcessor: Send + Sync {
    fn process_batch(&self, queue_id: u32, packets: &mut [RxPacket]) -> Result<()>;
    
    fn on_start(&self, worker_id: usize) -> Result<()> {
        let _ = worker_id;
        Ok(())
    }
    
    fn on_stop(&self, worker_id: usize) -> Result<()> {
        let _ = worker_id;
        Ok(());
    }
}

/// XDP task for async runtime integration
pub struct XdpTask {
    runtime: Arc<XdpRuntime>,
    worker_id: usize,
    queue_id: u32,
}

impl XdpTask {
    pub fn new(runtime: Arc<XdpRuntime>, worker_id: usize, queue_id: u32) -> Self {
        Self { runtime, worker_id, queue_id }
    }
    
    pub fn run(&self) -> Result<()> {
        let processor = self.runtime.processor.lock().as_ref().cloned();
        let processor = match processor {
            Some(p) => p,
            None => return Err(XdpError::InvalidConfig("No packet processor set".into())),
        };
        
        processor.on_start(self.worker_id)?;
        
        let socket = {
            let sockets = self.runtime.sockets.lock();
            sockets.get(self.queue_id as usize).cloned()
        };
        
        let socket = match socket {
            Some(s) => s,
            None => return Err(XdpError::SocketNotBound(self.queue_id)),
        };
        
        let shutdown = self.runtime.shutdown.clone();
        
        while !*shutdown.lock() {
            match socket.recv(64) {
                Ok(mut packets) if !packets.is_empty() => {
                    if let Err(e) = processor.process_batch(self.queue_id, &mut packets) {
                        eprintln!("Packet processing error: {}", e);
                    }
                    
                    // Send responses if any
                    // (In real implementation, processor would return TX packets)
                }
                Ok(_) => {
                    // No packets, yield
                    thread::yield_now();
                }
                Err(e) if e.is_retryable() => {
                    thread::yield_now();
                }
                Err(e) => {
                    eprintln!("RX error on queue {}: {}", self.queue_id, e);
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
        
        processor.on_stop(self.worker_id)?;
        Ok(())
    }
}

impl XdpRuntime {
    /// Create a new XDP runtime
    pub fn new(config: XdpConfig) -> Result<Self> {
        // Create UMEM
        let umem = Arc::new(Umem::new(config.umem.clone())?);
        
        // Create sockets for each queue
        let mut sockets = Vec::new();
        for i in 0..config.queue_count {
            let socket = AfXdpSocket::with_config(umem.clone(), i, config.socket.clone())?;
            socket.bind(&config.interface, i, config.xdp_flags)?;
            sockets.push(Arc::new(socket));
        }
        
        // Create load balancer if enabled
        let load_balancer = if config.enable_load_balancer {
            Some(LoadBalancer::new(&Arc::new(Self {
                config: config.clone(),
                umem: umem.clone(),
                sockets: Mutex::new(sockets.clone()),
                load_balancer: Mutex::new(None),
                tls_offload: Mutex::new(None),
                congestion_control: Mutex::new(None),
                stats_collector: Mutex::new(None),
                worker_handles: Mutex::new(Vec::new()),
                shutdown: Arc::new(Mutex::new(false)),
                processor: Mutex::new(None),
            }))?)
        } else {
            None
        };
        
        // Create TLS offload if enabled
        let tls_offload = if config.enable_tls_offload {
            let rt = Arc::new(Self {
                config: config.clone(),
                umem: umem.clone(),
                sockets: Mutex::new(sockets.clone()),
                load_balancer: Mutex::new(None),
                tls_offload: Mutex::new(None),
                congestion_control: Mutex::new(None),
                stats_collector: Mutex::new(None),
                worker_handles: Mutex::new(Vec::new()),
                shutdown: Arc::new(Mutex::new(false)),
                processor: Mutex::new(None),
            });
            Some(TlsOffload::new(&rt, crate::tls_offload::TlsConfig::default())?)
        } else {
            None
        };
        
        // Create congestion control if enabled
        let congestion_control = if config.enable_congestion_control {
            Some(CongestionControl::new(crate::congestion::CongestionAlgorithm::Bbr))
        } else {
            None
        };
        
        // Create stats collector
        let stats_collector = Some(StatsCollector::new(config.stats_interval_ms));
        
        Ok(Self {
            config,
            umem,
            sockets: Mutex::new(sockets),
            load_balancer,
            tls_offload,
            congestion_control,
            stats_collector,
            worker_handles: Mutex::new(Vec::new()),
            shutdown: Arc::new(Mutex::new(false)),
            processor: Mutex::new(None),
        })
    }
    
    /// Get configuration
    pub fn config(&self) -> &XdpConfig {
        &self.config
    }
    
    /// Get UMEM
    pub fn umem(&self) -> &Arc<Umem> {
        &self.umem
    }
    
    /// Get socket by queue ID
    pub fn socket(&self, queue_id: u32) -> Option<Arc<AfXdpSocket>> {
        self.sockets.lock().get(queue_id as usize).cloned()
    }
    
    /// Get all sockets
    pub fn sockets(&self) -> Vec<Arc<AfXdpSocket>> {
        self.sockets.lock().clone()
    }
    
    /// Get load balancer
    pub fn load_balancer(&self) -> Option<LoadBalancer> {
        self.load_balancer.lock().clone()
    }
    
    /// Get TLS offload
    pub fn tls_offload(&self) -> Option<TlsOffload> {
        self.tls_offload.lock().clone()
    }
    
    /// Get congestion control
    pub fn congestion_control(&self) -> Option<CongestionControl> {
        self.congestion_control.lock().clone()
    }
    
    /// Get stats collector
    pub fn stats_collector(&self) -> Option<StatsCollector> {
        self.stats_collector.lock().clone()
    }
    
    /// Set packet processor
    pub fn set_processor<P: PacketProcessor + 'static>(&self, processor: P) {
        *self.processor.lock() = Some(Box::new(processor));
    }
    
    /// Run packet processing loop on current thread
    pub fn run_packet_loop<F>(&self, queue_id: u32, mut handler: F) -> Result<()>
    where
        F: FnMut(&mut [RxPacket]) -> Result<()> + Send + 'static,
    {
        let socket = self.socket(queue_id)
            .ok_or(XdpError::SocketNotBound(queue_id))?;
        
        let shutdown = self.shutdown.clone();
        
        while !*shutdown.lock() {
            match socket.recv(64) {
                Ok(mut packets) if !packets.is_empty() => {
                    if let Err(e) = handler(&mut packets) {
                        eprintln!("Handler error: {}", e);
                    }
                }
                Ok(_) => {
                    thread::yield_now();
                }
                Err(e) if e.is_retryable() => {
                    thread::yield_now();
                }
                Err(e) => {
                    eprintln!("RX error: {}", e);
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
        
        Ok(())
    }
    
    /// Start worker threads
    pub fn start_workers(&self, num_workers: usize) -> Result<()> {
        if *self.shutdown.lock() {
            return Err(XdpError::InvalidConfig("Runtime is shutting down".into()));
        }
        
        let runtime = Arc::new(self.clone());
        
        for i in 0..num_workers {
            let queue_id = (i % self.config.queue_count as usize) as u32;
            let rt = runtime.clone();
            let handle = thread::Builder::new()
                .name(format!("xdp-worker-{}", i))
                .spawn(move || {
                    if let Err(e) = XdpTask::new(rt, i, queue_id).run() {
                        eprintln!("Worker {} error: {}", i, e);
                    }
                })
                .map_err(|e| XdpError::IoError(e))?;
            
            self.worker_handles.lock().push(handle);
        }
        
        Ok(())
    }
    
    /// Shutdown the runtime
    pub fn shutdown(&self) -> Result<()> {
        *self.shutdown.lock() = true;
        
        let handles = std::mem::take(&mut *self.worker_handles.lock());
        for handle in handles {
            let _ = handle.join();
        }
        
        // Disable load balancer
        if let Some(lb) = self.load_balancer.lock().as_ref() {
            let _ = lb.disable();
        }
        
        Ok(())
    }
    
    /// Send packets on queue
    pub fn send_packets(&self, queue_id: u32, packets: &mut [TxPacket]) -> Result<u32> {
        let socket = self.socket(queue_id)
            .ok_or(XdpError::SocketNotBound(queue_id))?;
        
        socket.send(packets)
    }
}

impl Clone for XdpRuntime {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            umem: self.umem.clone(),
            sockets: Mutex::new(self.sockets.lock().clone()),
            load_balancer: Mutex::new(self.load_balancer.lock().clone()),
            tls_offload: Mutex::new(self.tls_offload.lock().clone()),
            congestion_control: Mutex::new(self.congestion_control.lock().clone()),
            stats_collector: Mutex::new(self.stats_collector.lock().clone()),
            worker_handles: Mutex::new(Vec::new()),
            shutdown: self.shutdown.clone(),
            processor: Mutex::new(None),
        }
    }
}

impl Drop for XdpRuntime {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Default packet processor that echoes packets
pub struct EchoProcessor;

impl PacketProcessor for EchoProcessor {
    fn process_batch(&self, _queue_id: u32, packets: &mut [RxPacket]) -> Result<()> {
        // Echo: swap src/dst MAC
        for pkt in packets {
            if pkt.len >= 14 {
                let data = unsafe { std::slice::from_raw_parts_mut(pkt.data as *mut u8, pkt.len as usize) };
                // Swap MAC addresses (first 12 bytes) using split_at_mut for proper non-overlapping borrows
                let (first, second) = data.split_at_mut(6);
                let mut tmp = [0u8; 6];
                tmp.copy_from_slice(first);
                first.copy_from_slice(&second[..6]);
                second[..6].copy_from_slice(&tmp);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_xdp_task_creation() {
        let _ = XdpTask::new;
    }
}