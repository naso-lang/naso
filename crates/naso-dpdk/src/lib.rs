#![allow(clippy::too_many_arguments)]
#![warn(missing_docs)]

//! Naso DPDK Integration — Phase 34.1
//!
//! Userspace NIC driver for line-rate packet processing (10M+ pps/core).
//! Provides zero-copy packet I/O by bypassing the kernel network stack.

/// # Architecture
///
/// ```text
/// Application
///     │
///     ▼
/// ┌─────────────────────────────────────┐
/// │        Naso Async Runtime           │
/// │  ┌─────────────────────────────┐   │
/// │  │      naso-dpdk crate        │   │
/// │  │  ┌─────────┐ ┌───────────┐  │   │
/// │  │  │  EAL    │ │ Mempool   │  │   │
/// │  │  │  Init   │ │ (mbufs)   │  │   │
/// │  │  └────┬────┘ └─────┬─────┘  │   │
/// │  │       │           │         │   │
/// │  │  ┌────▼─────┐ ┌───▼───────┐  │   │
/// │  │  │ Ethdev   │ │   Ring    │  │   │
/// │  │  │ (NIC)    │ │ (lock-free│  │   │
/// │  │  │ RX/TX    │ │  queues)  │  │   │
/// │  │  └──────────┘ └───────────┘  │   │
/// │  └─────────────────────────────┘   │
/// └─────────────────────────────────────┘
///     │                    │
///     ▼                    ▼
///  RX Queue             TX Queue
///     │                    │
///     └──────────┬─────────┘
///                ▼
///         ┌──────────────┐
///         │   NIC HW     │  (Intel E810, Mellanox CX6, etc.)
///         └──────────────┘
/// ```

/// # Features
///
/// - **EAL Initialization**: Automatic DPDK Environment Abstraction Layer setup
/// - **Mempool Management**: Pre-allocated packet buffers (mbufs) with NUMA awareness
/// - **Ethdev Operations**: NIC configuration, RX/TX queue setup, promiscuous mode
/// - **Lock-free Rings**: High-performance inter-core packet passing
/// - **Async Integration**: Seamless integration with Naso's work-stealing runtime
/// - **Statistics**: Real-time port/link statistics collection

/// # Requirements
///
/// - Linux kernel with `uio` or `vfio-pci` module loaded
/// - Hugepages mounted (typically 1GB pages for best performance)
/// - NIC bound to DPDK-compatible driver (e.g., `igb_uio`, `vfio-pci`)
/// - Root or `CAP_SYS_ADMIN` + `CAP_IPC_LOCK` capabilities

/// # Example
///
/// ```rust,no_run
/// use naso_dpdk::{DpdkRuntime, DpdkConfig, PortConfig};
///
/// fn main() -> Result<(), Box<dyn std::error::Error>> {
///     // Initialize DPDK EAL
///     let config = DpdkConfig::default()
///         .with_hugepages("/mnt/huge")
///         .with_coremask(0xF)  // Use cores 0-3
///         .with_memory_channels(4);
///
///     let dpdk = DpdkRuntime::new(config)?;
///
///     // Configure port
///     let port_config = PortConfig::default()
///         .with_rx_queues(4)
///         .with_tx_queues(4)
///         .with_mtu(9000)
///         .promiscuous(true);
///
///     let port_id = dpdk.setup_port(0, port_config)?;
///
///     // Start packet processing
///     dpdk.start_port(port_id)?;
///
///     // Run packet processing loop
///     dpdk.run_packet_loop(|pkt| {
///         // Process packet
///         println!("Received packet: {} bytes", pkt.len());
///         // Echo back
///         dpdk.send_packet(port_id, pkt)?;
///         Ok(())
///     })?;
///
///     Ok(())
/// }
/// ```

pub mod eal;
pub mod mempool;
pub mod ethdev;
pub mod ring;
pub mod stats;
pub mod packet;
pub mod async_integration;
pub mod error;
pub mod config;

#[cfg(feature = "dpdk")]
pub mod ffi;

pub use config::{DpdkConfig, PortConfig, QueueConfig, MempoolConfig};
pub use eal::Eal;
pub use config::EalConfig;
pub use mempool::{Mempool, MempoolBuilder};
pub use ethdev::{Ethdev, Port, PortId, RxQueue, TxQueue};
pub use ring::{Ring, RingBuilder};
pub use stats::{PortStats, LinkStatus};
pub use packet::{Packet, PacketRef, PacketMut, Mbuf};
pub use async_integration::{DpdkRuntime, DpdkTask, PacketProcessor};
pub use error::{DpdkError, Result};

#[cfg(feature = "dpdk")]
pub use ffi::{naso_dpdk_init, naso_dpdk_port_setup, naso_dpdk_rx_burst, naso_dpdk_tx_burst};

/// Naso DPDK version
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Re-export constants from config
pub use config::{DEFAULT_DESC_COUNT, DEFAULT_MEMPOOL_CACHE, DEFAULT_MBUF_SIZE, MAX_PORTS, MAX_QUEUES_PER_PORT};

/// Check if DPDK is available on the system
pub fn is_dpdk_available() -> bool {
    #[cfg(feature = "dpdk")]
    {
        // Try to initialize EAL with minimal args
        let args = vec!["naso-dpdk", "--no-huge", "--no-pci"];
        let argc = args.len() as i32;
        let argv: Vec<*const i8> = args.iter()
            .map(|s| std::ffi::CString::new(*s).unwrap().into_raw())
            .collect();
        
        let result = unsafe { dpdk_sys::rte_eal_init(argc, argv.as_ptr() as *mut _) };
        if result >= 0 {
            unsafe { dpdk_sys::rte_eal_cleanup() };
            true
        } else {
            false
        }
    }
    #[cfg(not(feature = "dpdk"))]
    {
        false
    }
}

/// Get the number of available DPDK ports
pub fn available_ports() -> Vec<PortId> {
    #[cfg(feature = "dpdk")]
    {
        let count = unsafe { dpdk_sys::rte_eth_dev_count_avail() };
        (0..count).map(|i| PortId(i)).collect()
    }
    #[cfg(not(feature = "dpdk"))]
    {
        Vec::new()
    }
}

/// Initialize the DPDK subsystem with default configuration
pub fn init_default() -> Result<DpdkRuntime> {
    DpdkRuntime::new(DpdkConfig::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constants() {
        assert_eq!(DEFAULT_DESC_COUNT, 1024);
        assert_eq!(DEFAULT_MEMPOOL_CACHE, 256);
        assert!(DEFAULT_MBUF_SIZE > 2048);
        assert_eq!(MAX_PORTS, 32);
        assert_eq!(MAX_QUEUES_PER_PORT, 64);
    }

    #[test]
    fn test_version() {
        assert!(!VERSION.is_empty());
    }
}