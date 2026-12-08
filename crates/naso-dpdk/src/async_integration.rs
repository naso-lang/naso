//! Async integration with Naso's work-stealing runtime

use crate::config::{DpdkConfig, PortConfig};
use crate::ethdev::{Ethdev, Port, PortId};
use crate::error::{DpdkError, Result};
use crate::mempool::Mempool;
use crate::packet::Packet;
use crate::ring::Ring;
use crossbeam::queue::SegQueue;
use parking_lot::Mutex;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// DPDK runtime integrated with Naso async runtime
pub struct DpdkRuntime {
    config: DpdkConfig,
    ethdev: Arc<Ethdev>,
    mempool: Arc<Mempool>,
    ports: Mutex<Vec<Arc<Port>>>,
    worker_handles: Mutex<Vec<thread::JoinHandle<()>>>,
    shutdown: Arc<Mutex<bool>>,
    /// Packet processing callback
    processor: Mutex<Option<Box<dyn PacketProcessor + Send + Sync>>>,
}

/// Trait for packet processing
pub trait PacketProcessor: Send + Sync {
    /// Process a batch of packets
    fn process_batch(&self, port_id: PortId, packets: &mut [Packet]) -> Result<()>;
    
    /// Called when worker starts
    fn on_start(&self, worker_id: usize) -> Result<()> {
        let _ = worker_id;
        Ok(())
    }
    
    /// Called when worker stops
    fn on_stop(&self, worker_id: usize) -> Result<()> {
        let _ = worker_id;
        Ok(())
    }
}

/// DPDK task for async runtime integration
pub struct DpdkTask {
    runtime: Arc<DpdkRuntime>,
    worker_id: usize,
}

impl DpdkTask {
    /// Create a new DPDK task
    pub fn new(runtime: Arc<DpdkRuntime>, worker_id: usize) -> Self {
        Self { runtime, worker_id }
    }
    
    /// Run the packet processing loop
    pub fn run(&self) -> Result<()> {
        let processor = self.runtime.processor.lock().as_ref().cloned();
        let processor = match processor {
            Some(p) => p,
            None => return Err(DpdkError::InvalidConfig("No packet processor set".into())),
        };
        
        processor.on_start(self.worker_id)?;
        
        let ports = self.runtime.ports.lock().clone();
        let shutdown = self.runtime.shutdown.clone();
        
        // Main processing loop
        while !*shutdown.lock() {
            let mut any_work = false;
            
            for port in &ports {
                if !port.is_started() {
                    continue;
                }
                
                let rx_queues = port.rx_queues.lock();
                let tx_queues = port.tx_queues.lock();
                
                for (qid, rx_queue) in rx_queues.iter().enumerate() {
                    let mut packets: Vec<Packet> = Vec::with_capacity(32);
                    packets.resize(32, unsafe { std::mem::zeroed() });
                    
                    match rx_queue.rx_burst(&mut packets) {
                        Ok(nb_rx) if nb_rx > 0 => {
                            packets.truncate(nb_rx as usize);
                            
                            // Process packets
                            if let Err(e) = processor.process_batch(port.id(), &mut packets) {
                                eprintln!("Packet processing error: {}", e);
                            }
                            
                            // Send processed packets back
                            if let Some(tx_queue) = tx_queues.get(qid) {
                                let _ = tx_queue.tx_burst(&mut packets);
                            }
                            
                            any_work = true;
                        }
                        Ok(_) => {} // No packets
                        Err(e) if e.is_retryable() => {}
                        Err(e) => {
                            eprintln!("RX burst error on port {} queue {}: {}", port.id().0, qid, e);
                        }
                    }
                }
            }
            
            if !any_work {
                // Yield to avoid busy-waiting
                thread::yield_now();
            }
        }
        
        processor.on_stop(self.worker_id)?;
        Ok(())
    }
}

impl DpdkRuntime {
    /// Create a new DPDK runtime
    pub fn new(config: DpdkConfig) -> Result<Self> {
        // Initialize EAL
        crate::eal::Eal::new(config.eal.clone())?;
        
        // Create mempool
        let mempool = Arc::new(Mempool::new(config.mempool.clone())?);
        
        // Create ethdev
        let ethdev = Arc::new(Ethdev::new());
        
        Ok(Self {
            config,
            ethdev,
            mempool,
            ports: Mutex::new(Vec::new()),
            worker_handles: Mutex::new(Vec::new()),
            shutdown: Arc::new(Mutex::new(false)),
            processor: Mutex::new(None),
        })
    }
    
    /// Get the configuration
    pub fn config(&self) -> &DpdkConfig {
        &self.config
    }
    
    /// Get the ethdev manager
    pub fn ethdev(&self) -> &Arc<Ethdev> {
        &self.ethdev
    }
    
    /// Get the mempool
    pub fn mempool(&self) -> &Arc<Mempool> {
        &self.mempool
    }
    
    /// Setup and start a port
    pub fn setup_port(&self, port_id: PortId, config: PortConfig) -> Result<Arc<Port>> {
        let port = self.ethdev.setup_port(port_id, config, self.mempool.clone())?;
        self.ethdev.start_port(port_id)?;
        self.ports.lock().push(port.clone());
        Ok(port)
    }
    
    /// Start a previously setup port
    pub fn start_port(&self, port_id: PortId) -> Result<()> {
        self.ethdev.start_port(port_id)
    }
    
    /// Stop a port
    pub fn stop_port(&self, port_id: PortId) -> Result<()> {
        self.ethdev.stop_port(port_id)
    }
    
    /// Set the packet processor
    pub fn set_processor<P: PacketProcessor + 'static>(&self, processor: P) {
        *self.processor.lock() = Some(Box::new(processor));
    }
    
    /// Run the packet processing loop on current thread
    pub fn run_packet_loop<F>(&self, mut handler: F) -> Result<()>
    where
        F: FnMut(&mut [Packet]) -> Result<()> + Send + 'static,
    {
        let ports = self.ports.lock().clone();
        let shutdown = self.shutdown.clone();
        
        while !*shutdown.lock() {
            let mut any_work = false;
            
            for port in &ports {
                if !port.is_started() {
                    continue;
                }
                
                let rx_queues = port.rx_queues.lock();
                let tx_queues = port.tx_queues.lock();
                
                for (qid, rx_queue) in rx_queues.iter().enumerate() {
                    let mut packets: Vec<Packet> = Vec::with_capacity(32);
                    packets.resize(32, unsafe { std::mem::zeroed() });
                    
                    match rx_queue.rx_burst(&mut packets) {
                        Ok(nb_rx) if nb_rx > 0 => {
                            packets.truncate(nb_rx as usize);
                            
                            if let Err(e) = handler(&mut packets) {
                                eprintln!("Handler error: {}", e);
                            }
                            
                            if let Some(tx_queue) = tx_queues.get(qid) {
                                let _ = tx_queue.tx_burst(&mut packets);
                            }
                            
                            any_work = true;
                        }
                        Ok(_) => {}
                        Err(e) if e.is_retryable() => {}
                        Err(e) => {
                            eprintln!("RX error: {}", e);
                        }
                    }
                }
            }
            
            if !any_work {
                std::thread::yield_now();
            }
        }
        
        Ok(())
    }
    
    /// Start worker threads
    pub fn start_workers(&self, num_workers: usize) -> Result<()> {
        if *self.shutdown.lock() {
            return Err(DpdkError::InvalidConfig("Runtime is shutting down".into()));
        }
        
        let runtime = Arc::new(self.clone());
        
        for i in 0..num_workers {
            let rt = runtime.clone();
            let handle = thread::Builder::new()
                .name(format!("dpdk-worker-{}", i))
                .spawn(move || {
                    if let Err(e) = DpdkTask::new(rt, i).run() {
                        eprintln!("Worker {} error: {}", i, e);
                    }
                })
                .map_err(|e| DpdkError::IoError(e))?;
            
            self.worker_handles.lock().push(handle);
        }
        
        Ok(())
    }
    
    /// Shutdown the runtime
    pub fn shutdown(&self) -> Result<()> {
        *self.shutdown.lock() = true;
        
        // Stop all ports
        for port in self.ports.lock().iter() {
            let _ = self.stop_port(port.id());
        }
        
        // Wait for workers
        let handles = std::mem::take(&mut *self.worker_handles.lock());
        for handle in handles {
            let _ = handle.join();
        }
        
        Ok(())
    }
    
    /// Get list of ports
    pub fn ports(&self) -> Vec<Arc<Port>> {
        self.ports.lock().clone()
    }
    
    /// Send packet on port
    pub fn send_packet(&self, port_id: PortId, queue_id: u16, mut packet: Packet) -> Result<()> {
        let port = self.ethdev.get_port(port_id)
            .ok_or(DpdkError::PortNotFound(port_id.0))?;
        
        let tx_queue = port.tx_queue(queue_id)
            .ok_or(DpdkError::QueueSetupFailed(port_id.0, queue_id, "TX queue not found".into()))?;
        
        let mut packets = vec![packet];
        let _ = tx_queue.tx_burst(&mut packets);
        Ok(())
    }
    
    /// Receive packets from port
    pub fn recv_packets(&self, port_id: PortId, queue_id: u16, max_packets: usize) -> Result<Vec<Packet>> {
        let port = self.ethdev.get_port(port_id)
            .ok_or(DpdkError::PortNotFound(port_id.0))?;
        
        let rx_queue = port.rx_queue(queue_id)
            .ok_or(DpdkError::QueueSetupFailed(port_id.0, queue_id, "RX queue not found".into()))?;
        
        let mut packets: Vec<Packet> = Vec::with_capacity(max_packets);
        packets.resize(max_packets, unsafe { std::mem::zeroed() });
        
        let nb_rx = rx_queue.rx_burst(&mut packets)?;
        packets.truncate(nb_rx as usize);
        Ok(packets)
    }
}

impl Clone for DpdkRuntime {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            ethdev: self.ethdev.clone(),
            mempool: self.mempool.clone(),
            ports: Mutex::new(self.ports.lock().clone()),
            worker_handles: Mutex::new(Vec::new()),
            shutdown: self.shutdown.clone(),
            processor: Mutex::new(None),
        }
    }
}

impl Drop for DpdkRuntime {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Default packet processor that echoes packets
pub struct EchoProcessor;

impl PacketProcessor for EchoProcessor {
    fn process_batch(&self, _port_id: PortId, packets: &mut [Packet]) -> Result<()> {
        // Echo: swap src/dst MAC and send back
        for pkt in packets {
            if pkt.len() >= 14 {
                let data = pkt.data_mut();
                // Swap MAC addresses (first 12 bytes) using a temporary buffer
                let mut tmp = [0u8; 6];
                tmp.copy_from_slice(&data[0..6]);
                data[0..6].copy_from_slice(&data[6..12]);
                data[6..12].copy_from_slice(&tmp);
            }
        }
        Ok(())
    }
}

/// Statistics processor that collects metrics
pub struct StatsProcessor {
    stats_tx: crossbeam::channel::Sender<PortSnapshot>,
}

impl StatsProcessor {
    pub fn new(stats_tx: crossbeam::channel::Sender<PortSnapshot>) -> Self {
        Self { stats_tx }
    }
}

impl PacketProcessor for StatsProcessor {
    fn process_batch(&self, port_id: PortId, packets: &mut [Packet]) -> Result<()> {
        // Just count packets
        let _ = self.stats_tx.try_send(PortSnapshot {
            port_id,
            timestamp: std::time::Instant::now(),
            stats: crate::ethdev::PortStats {
                ipackets: packets.len() as u64,
                opackets: 0,
                ibytes: packets.iter().map(|p| p.len() as u64).sum(),
                obytes: 0,
                imissed: 0,
                ierrors: 0,
                oerrors: 0,
                rx_nombuf: 0,
            },
            link: None,
            rx_pps: 0.0,
            tx_pps: 0.0,
            rx_bps: 0.0,
            tx_bps: 0.0,
            total_rx_packets: packets.len() as u64,
            total_tx_packets: 0,
            total_rx_bytes: packets.iter().map(|p| p.len() as u64).sum(),
            total_tx_bytes: 0,
            total_rx_errors: 0,
            total_tx_errors: 0,
            total_rx_missed: 0,
            total_rx_nombuf: 0,
        });
        
        // Echo back
        for pkt in packets {
            if pkt.len() >= 14 {
                let data = pkt.data_mut();
                data[0..6].swap_with_slice(&mut data[6..12]);
            }
        }
        Ok(())
    }
}

/// PortSnapshot for async integration
pub use crate::stats::PortSnapshot;

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_dpdk_task_creation() {
        // Just verify types compile
        let _ = DpdkTask::new;
    }
}