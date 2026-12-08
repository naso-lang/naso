//! Configuration structures for XDP/AF_XDP integration

use std::path::PathBuf;

/// Default UMEM frame size
pub const DEFAULT_FRAME_SIZE: u32 = 2048;

/// Default UMEM frame count
pub const DEFAULT_FRAME_COUNT: u32 = 4096;

/// Default RX/TX queue size
pub const DEFAULT_QUEUE_SIZE: u32 = 1024;

/// Maximum number of queues
pub const MAX_QUEUES: usize = 64;

/// XDP runtime configuration
#[derive(Debug, Clone)]
pub struct XdpConfig {
    /// Network interface name
    pub interface: String,
    /// Number of queues
    pub queue_count: u32,
    /// XDP program flags
    pub xdp_flags: u32,
    /// UMEM configuration
    pub umem: UmemConfig,
    /// Socket configuration
    pub socket: SocketConfig,
    /// XDP program configuration
    pub program: ProgramConfig,
    /// Enable load balancer
    pub enable_load_balancer: bool,
    /// Enable TLS offload
    pub enable_tls_offload: bool,
    /// Enable congestion control
    pub enable_congestion_control: bool,
    /// Worker threads
    pub worker_threads: usize,
    /// Stats collection interval (ms)
    pub stats_interval_ms: u64,
}

impl Default for XdpConfig {
    fn default() -> Self {
        Self {
            interface: "eth0".to_string(),
            queue_count: 1,
            xdp_flags: 0, // XDP_FLAGS_DRV_MODE
            umem: UmemConfig::default(),
            socket: SocketConfig::default(),
            program: ProgramConfig::default(),
            enable_load_balancer: false,
            enable_tls_offload: false,
            enable_congestion_control: false,
            worker_threads: num_cpus::get(),
            stats_interval_ms: 1000,
        }
    }
}

impl XdpConfig {
    /// Set interface
    pub fn with_interface(mut self, iface: impl Into<String>) -> Self {
        self.interface = iface.into();
        self
    }
    
    /// Set queue count
    pub fn with_queue_count(mut self, count: u32) -> Self {
        self.queue_count = count.min(super::MAX_QUEUES as u32);
        self
    }
    
    /// Set XDP flags
    pub fn with_xdp_flags(mut self, flags: u32) -> Self {
        self.xdp_flags = flags;
        self
    }
    
    /// Set UMEM config
    pub fn with_umem(mut self, umem: UmemConfig) -> Self {
        self.umem = umem;
        self
    }
    
    /// Set socket config
    pub fn with_socket(mut self, socket: SocketConfig) -> Self {
        self.socket = socket;
        self
    }
    
    /// Set program config
    pub fn with_program(mut self, program: ProgramConfig) -> Self {
        self.program = program;
        self
    }
    
    /// Enable load balancer
    pub fn with_load_balancer(mut self, enabled: bool) -> Self {
        self.enable_load_balancer = enabled;
        self
    }
    
    /// Enable TLS offload
    pub fn with_tls_offload(mut self, enabled: bool) -> Self {
        self.enable_tls_offload = enabled;
        self
    }
    
    /// Enable congestion control
    pub fn with_congestion_control(mut self, enabled: bool) -> Self {
        self.enable_congestion_control = enabled;
        self
    }
    
    /// Set worker threads
    pub fn with_worker_threads(mut self, threads: usize) -> Self {
        self.worker_threads = threads;
        self
    }
    
    /// Set stats interval
    pub fn with_stats_interval(mut self, interval_ms: u64) -> Self {
        self.stats_interval_ms = interval_ms;
        self
    }
}

/// UMEM (userspace memory) configuration
#[derive(Debug, Clone)]
pub struct UmemConfig {
    /// Frame size in bytes
    pub frame_size: u32,
    /// Number of frames
    pub frame_count: u32,
    /// Headroom for packet headers
    pub headroom: u32,
    /// Use hugepages
    pub use_hugepages: bool,
    /// Hugepage path
    pub hugepage_path: Option<PathBuf>,
    /// Flags
    pub flags: u32,
}

impl Default for UmemConfig {
    fn default() -> Self {
        Self {
            frame_size: super::DEFAULT_FRAME_SIZE,
            frame_count: super::DEFAULT_FRAME_COUNT,
            headroom: 256,
            use_hugepages: false,
            hugepage_path: None,
            flags: 0,
        }
    }
}

impl UmemConfig {
    /// Set frame size
    pub fn with_frame_size(mut self, size: u32) -> Self {
        self.frame_size = size;
        self
    }
    
    /// Set frame count
    pub fn with_frame_count(mut self, count: u32) -> Self {
        self.frame_count = count;
        self
    }
    
    /// Set headroom
    pub fn with_headroom(mut self, headroom: u32) -> Self {
        self.headroom = headroom;
        self
    }
    
    /// Enable hugepages
    pub fn with_hugepages(mut self, path: impl Into<PathBuf>) -> Self {
        self.use_hugepages = true;
        self.hugepage_path = Some(path.into());
        self
    }
}

/// AF_XDP socket configuration
#[derive(Debug, Clone)]
pub struct SocketConfig {
    /// RX queue size
    pub rx_queue_size: u32,
    /// TX queue size
    pub tx_queue_size: u32,
    /// Enable busy-poll
    pub busy_poll: bool,
    /// Busy-poll budget
    pub busy_poll_budget: u32,
    /// Enable zero-copy
    pub zero_copy: bool,
    /// Enable copy mode (fallback)
    pub copy_mode: bool,
    /// Flags
    pub flags: u32,
}

impl Default for SocketConfig {
    fn default() -> Self {
        Self {
            rx_queue_size: super::DEFAULT_QUEUE_SIZE,
            tx_queue_size: super::DEFAULT_QUEUE_SIZE,
            busy_poll: false,
            busy_poll_budget: 64,
            zero_copy: true,
            copy_mode: false,
            flags: 0,
        }
    }
}

impl SocketConfig {
    /// Set RX queue size
    pub fn with_rx_queue_size(mut self, size: u32) -> Self {
        self.rx_queue_size = size;
        self
    }
    
    /// Set TX queue size
    pub fn with_tx_queue_size(mut self, size: u32) -> Self {
        self.tx_queue_size = size;
        self
    }
    
    /// Enable busy-poll
    pub fn with_busy_poll(mut self, enabled: bool) -> Self {
        self.busy_poll = enabled;
        self
    }
    
    /// Set busy-poll budget
    pub fn with_busy_poll_budget(mut self, budget: u32) -> Self {
        self.busy_poll_budget = budget;
        self
    }
    
    /// Enable zero-copy
    pub fn with_zero_copy(mut self, enabled: bool) -> Self {
        self.zero_copy = enabled;
        self
    }
    
    /// Enable copy mode
    pub fn with_copy_mode(mut self, enabled: bool) -> Self {
        self.copy_mode = enabled;
        self
    }
}

/// XDP program configuration
#[derive(Debug, Clone)]
pub struct ProgramConfig {
    /// Program type (xdp, socket_filter, etc.)
    pub program_type: String,
    /// Attach mode (drv, skb, hw)
    pub attach_mode: String,
    /// Program source (file path or inline)
    pub source: Option<String>,
    /// Program name
    pub name: String,
    /// Section name in ELF
    pub section: String,
    /// Map pin path
    pub map_pin_path: Option<String>,
}

impl Default for ProgramConfig {
    fn default() -> Self {
        Self {
            program_type: "xdp".to_string(),
            attach_mode: "drv".to_string(),
            source: None,
            name: "naso-xdp".to_string(),
            section: "xdp".to_string(),
            map_pin_path: None,
        }
    }
}

impl ProgramConfig {
    /// Set program type
    pub fn with_type(mut self, prog_type: impl Into<String>) -> Self {
        self.program_type = prog_type.into();
        self
    }
    
    /// Set attach mode
    pub fn with_attach_mode(mut self, mode: impl Into<String>) -> Self {
        self.attach_mode = mode.into();
        self
    }
    
    /// Set program source
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }
    
    /// Set program name
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }
    
    /// Set section name
    pub fn with_section(mut self, section: impl Into<String>) -> Self {
        self.section = section.into();
        self
    }
    
    /// Set map pin path
    pub fn with_map_pin_path(mut self, path: impl Into<String>) -> Self {
        self.map_pin_path = Some(path.into());
        self
    }
}

/// XDP flags (matching kernel definitions)
pub mod xdp_flags {
    /// Driver mode (default)
    pub const XDP_FLAGS_DRV_MODE: u32 = 0;
    /// SKB mode (generic XDP)
    pub const XDP_FLAGS_SKB_MODE: u32 = 1 << 0;
    /// Hardware mode (native XDP)
    pub const XDP_FLAGS_HW_MODE: u32 = 1 << 1;
    /// Update program without detaching
    pub const XDP_FLAGS_UPDATE_IF_NOEXIST: u32 = 1 << 2;
    /// Replace existing program
    pub const XDP_FLAGS_REPLACE: u32 = 1 << 3;
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_xdp_config_default() {
        let config = XdpConfig::default();
        assert_eq!(config.interface, "eth0");
        assert_eq!(config.queue_count, 1);
        assert_eq!(config.worker_threads, num_cpus::get());
    }
    
    #[test]
    fn test_xdp_config_builder() {
        let config = XdpConfig::default()
            .with_interface("eth1")
            .with_queue_count(4)
            .with_worker_threads(8);
        assert_eq!(config.interface, "eth1");
        assert_eq!(config.queue_count, 4);
        assert_eq!(config.worker_threads, 8);
    }
}