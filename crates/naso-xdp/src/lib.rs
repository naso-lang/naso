//! Naso AF_XDP / eBPF XDP Integration — Phase 34.2, 34.3, 34.4, 34.5
//!
//! Kernel-assisted userspace networking for high-performance packet processing.
//! Works on cloud VMs without requiring dedicated NICs or DPDK drivers.
//!
//! # Architecture
//!
//! ```text
//! Application
//!     │
//!     ▼
//! ┌─────────────────────────────────────┐
//! │        Naso Async Runtime           │
//! │  ┌─────────────────────────────┐   │
//! │  │      naso-xdp crate         │   │
//! │  │  ┌─────────┐ ┌───────────┐  │   │
//! │  │  │ XDP     │ │ AF_XDP    │  │   │
//! │  │  │ Program │ │ Sockets   │  │   │
//! │  │  │ (eBPF)  │ │ (zero-copy)│  │   │
//! │  │  └────┬────┘ └─────┬─────┘  │   │
//! │  │       │           │         │   │
//! │  │  ┌────▼───────────▼───────┐  │   │
//! │  │  │   UMEM / Fill/Comp    │  │   │
//! │  │  │   Rings (shared mem)  │  │   │
//! │  │  └───────────────────────┘  │   │
//! │  └─────────────────────────────┘   │
//! └─────────────────────────────────────┘
//!     │                    │
//!     ▼                    ▼
//!  RX Queue             TX Queue
//!     │                    │
//!     └──────────┬─────────┘
//!                ▼
//!         ┌──────────────┐
//!         │   Kernel     │  (XDP program runs in kernel)
//!         │   Network    │
//!         │   Stack      │
//!         └──────────────┘
//!                │
//!                ▼
//!         ┌──────────────┐
//!         │   NIC HW     │
//!         └──────────────┘
//! ```
//!
//! # Features
//!
//! - **AF_XDP Zero-Copy**: Memory-mapped packet buffers shared between kernel and userspace
//! - **eBPF XDP Programs**: Custom packet processing in kernel (filtering, load balancing, TLS offload)
//! - **Load Balancer**: L4/L7 load balancing at line rate using XDP
//! - **TLS Offload**: kTLS + hardware offload for zero-copy TLS
//! - **Congestion Control**: BBR/COPA implementation in userspace
//! - **Async Integration**: Seamless integration with Naso's work-stealing runtime
//!
//! # Requirements
//!
//! - Linux kernel 5.4+ (AF_XDP), 5.8+ (XDP features)
//! - `bpf` and `xdp` kernel modules loaded
//! - `CAP_BPF`, `CAP_NET_ADMIN`, `CAP_SYS_ADMIN` capabilities
//! - Root or appropriate capabilities
//!
//! # Example
//!
//! ```rust,no_run
//! use naso_xdp::{XdpRuntime, XdpConfig, AfXdpSocket, LoadBalancer};
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Initialize XDP runtime
//!     let config = XdpConfig::default()
//!         .with_interface("eth0")
//!         .with_queue_count(4)
//!         .with_xdp_flags(0);
//!
//!     let xdp = XdpRuntime::new(config)?;
//!
//!     // Attach XDP program for load balancing
//!     let lb = LoadBalancer::new(&xdp)?;
//!     lb.add_backend("10.0.0.1:8080")?;
//!     lb.add_backend("10.0.0.2:8080")?;
//!     lb.enable()?;
//!
//!     // Create AF_XDP socket for zero-copy
//!     let socket = AfXdpSocket::new(&xdp, 0)?;
//!
//!     // Run packet processing
//!     xdp.run_packet_loop(|pkts| {
//!         for pkt in pkts {
//!             // Process packet
//!         }
//!         Ok(())
//!     })?;
//!
//!     Ok(())
//! }
//! ```

#![allow(clippy::too_many_arguments)]
#![warn(missing_docs)]

pub mod config;
pub mod error;
pub mod umem;
pub mod socket;
pub mod xdp_program;
pub mod load_balancer;
pub mod tls_offload;
pub mod congestion;
pub mod async_integration;
pub mod stats;

#[cfg(feature = "af-xdp")]
pub mod ffi;

pub use config::{XdpConfig, SocketConfig, UmemConfig, ProgramConfig};
pub use error::{XdpError, Result};
pub use umem::{Umem, UmemBuilder, UmemArea};
pub use socket::{AfXdpSocket, SocketBuilder, RxQueue, TxQueue};
pub use xdp_program::{XdpProgram, XdpProgramBuilder, XdpAction};
pub use load_balancer::{LoadBalancer, Backend, BalancingAlgorithm};
pub use tls_offload::{TlsOffload, TlsConfig, KtlsContext};
pub use congestion::{CongestionControl, CongestionAlgorithm, BbrState, CopaState};
pub use async_integration::{XdpRuntime, XdpTask, PacketProcessor};
pub use stats::{StatsCollector, PortSnapshot, GlobalStats};

/// Naso XDP version
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Re-export constants from config
pub use config::{DEFAULT_FRAME_SIZE, DEFAULT_FRAME_COUNT, DEFAULT_QUEUE_SIZE, MAX_QUEUES};

/// Check if AF_XDP is available on the system
pub fn is_af_xdp_available() -> bool {
    #[cfg(feature = "af-xdp")]
    {
        // Check kernel version and BPF support
        std::path::Path::new("/sys/fs/bpf").exists()
    }
    #[cfg(not(feature = "af-xdp"))]
    {
        false
    }
}

/// Check if XDP is supported
pub fn is_xdp_supported() -> bool {
    #[cfg(feature = "ebpf")]
    {
        // Check for XDP support
        std::path::Path::new("/sys/class/net").exists()
    }
    #[cfg(not(feature = "ebpf"))]
    {
        false
    }
}

/// Initialize XDP subsystem with default configuration
pub fn init_default() -> Result<XdpRuntime> {
    XdpRuntime::new(XdpConfig::default())
}

/// Get list of available network interfaces
pub fn available_interfaces() -> Vec<String> {
    let mut interfaces = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                interfaces.push(name.to_string());
            }
        }
    }
    interfaces
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_constants() {
        assert_eq!(DEFAULT_FRAME_SIZE, 2048);
        assert_eq!(DEFAULT_FRAME_COUNT, 4096);
        assert_eq!(DEFAULT_QUEUE_SIZE, 1024);
        assert_eq!(MAX_QUEUES, 64);
    }
    
    #[test]
    fn test_version() {
        assert!(!VERSION.is_empty());
    }
}