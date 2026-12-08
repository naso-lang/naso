//! Configuration structures for DPDK integration

use std::path::PathBuf;

/// Default number of RX/TX descriptors per queue
pub const DEFAULT_DESC_COUNT: u16 = 1024;

/// Default mempool cache size
pub const DEFAULT_MEMPOOL_CACHE: u32 = 256;

/// Default packet buffer size (including headroom)
pub const DEFAULT_MBUF_SIZE: u16 = 2048 + 128; // 2KB data + 128B headroom

/// Maximum number of ports supported
pub const MAX_PORTS: usize = 32;

/// Maximum number of queues per port
pub const MAX_QUEUES_PER_PORT: usize = 64;

/// DPDK EAL configuration
#[derive(Debug, Clone)]
pub struct EalConfig {
    /// Hugepage configuration
    pub hugepages: Option<HugepageConfig>,
    /// Disable hugepages (use malloc instead)
    pub no_huge: bool,
    /// Disable PCI device scanning
    pub no_pci: bool,
    /// Core mask (hex) - cores to use for DPDK
    pub coremask: Option<u64>,
    /// Core list - comma-separated list of cores
    pub corelist: Option<String>,
    /// Number of memory channels
    pub memory_channels: Option<u32>,
    /// Memory per socket (e.g., "1024,1024")
    pub socket_mem: Option<String>,
    /// Hugepage sizes (e.g., "2M,1G")
    pub hugepage_sizes: Option<Vec<String>>,
    /// PCI allow list
    pub pci_allow: Option<Vec<String>>,
    /// PCI deny list
    pub pci_deny: Option<Vec<String>>,
    /// Log level (e.g., "pmd=8,eth=7")
    pub log_level: Option<String>,
    /// Process type (primary/secondary/auto)
    pub proc_type: Option<String>,
}

impl Default for EalConfig {
    fn default() -> Self {
        Self {
            hugepages: None,
            no_huge: false,
            no_pci: false,
            coremask: None,
            corelist: None,
            memory_channels: Some(4),
            socket_mem: None,
            hugepage_sizes: None,
            pci_allow: None,
            pci_deny: None,
            log_level: None,
            proc_type: Some("primary".to_string()),
        }
    }
}

impl EalConfig {
    /// Set hugepage directory
    pub fn with_hugepages_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.hugepages = Some(HugepageConfig::Dir(dir.into()));
        self
    }
    
    /// Set hugepage files prefix
    pub fn with_hugepages_files(mut self, files: Vec<String>) -> Self {
        self.hugepages = Some(HugepageConfig::Files(files));
        self
    }
    
    /// Disable hugepages
    pub fn no_huge(mut self) -> Self {
        self.no_huge = true;
        self
    }
    
    /// Disable PCI scanning
    pub fn no_pci(mut self) -> Self {
        self.no_pci = true;
        self
    }
    
    /// Set core mask (hex)
    pub fn with_coremask(mut self, mask: u64) -> Self {
        self.coremask = Some(mask);
        self
    }
    
    /// Set core list
    pub fn with_corelist(mut self, list: impl Into<String>) -> Self {
        self.corelist = Some(list.into());
        self
    }
    
    /// Set memory channels
    pub fn with_memory_channels(mut self, channels: u32) -> Self {
        self.memory_channels = Some(channels);
        self
    }
    
    /// Set socket memory
    pub fn with_socket_mem(mut self, mem: impl Into<String>) -> Self {
        self.socket_mem = Some(mem.into());
        self
    }
    
    /// Set hugepage sizes
    pub fn with_hugepage_sizes(mut self, sizes: Vec<String>) -> Self {
        self.hugepage_sizes = Some(sizes);
        self
    }
    
    /// Set PCI allow list
    pub fn with_pci_allow(mut self, allow: Vec<String>) -> Self {
        self.pci_allow = Some(allow);
        self
    }
    
    /// Set PCI deny list
    pub fn with_pci_deny(mut self, deny: Vec<String>) -> Self {
        self.pci_deny = Some(deny);
        self
    }
    
    /// Set log level
    pub fn with_log_level(mut self, level: impl Into<String>) -> Self {
        self.log_level = Some(level.into());
        self
    }
    
    /// Set process type
    pub fn with_proc_type(mut self, proc_type: impl Into<String>) -> Self {
        self.proc_type = Some(proc_type.into());
        self
    }
}

/// Hugepage configuration options
#[derive(Debug, Clone)]
pub enum HugepageConfig {
    /// Use a specific hugepage mount directory
    Dir(PathBuf),
    /// Use specific hugepage files
    Files(Vec<String>),
}

/// Port configuration
#[derive(Debug, Clone)]
pub struct PortConfig {
    /// Number of RX queues
    pub rx_queues: u16,
    /// Number of TX queues
    pub tx_queues: u16,
    /// MTU size
    pub mtu: u16,
    /// Enable promiscuous mode
    pub promiscuous: bool,
    /// Enable all multicast
    pub all_multicast: bool,
    /// Enable RX checksum offload
    pub rx_checksum_offload: bool,
    /// Enable TX checksum offload
    pub tx_checksum_offload: bool,
    /// Enable TSO (TCP segmentation offload)
    pub tso_offload: bool,
    /// Enable LRO (Large receive offload)
    pub lro_offload: bool,
    /// RX descriptor count per queue
    pub rx_desc_count: u16,
    /// TX descriptor count per queue
    pub tx_desc_count: u16,
    /// RSS (Receive Side Scaling) hash functions
    pub rss_hf: u64,
    /// RSS key (optional)
    pub rss_key: Option<Vec<u8>>,
}

impl Default for PortConfig {
    fn default() -> Self {
        Self {
            rx_queues: 1,
            tx_queues: 1,
            mtu: 1500,
            promiscuous: false,
            all_multicast: false,
            rx_checksum_offload: true,
            tx_checksum_offload: true,
            tso_offload: true,
            lro_offload: false,
            rx_desc_count: super::DEFAULT_DESC_COUNT,
            tx_desc_count: super::DEFAULT_DESC_COUNT,
            rss_hf: 0,
            rss_key: None,
        }
    }
}

impl PortConfig {
    /// Set number of RX queues
    pub fn with_rx_queues(mut self, queues: u16) -> Self {
        self.rx_queues = queues;
        self
    }
    
    /// Set number of TX queues
    pub fn with_tx_queues(mut self, queues: u16) -> Self {
        self.tx_queues = queues;
        self
    }
    
    /// Set MTU
    pub fn with_mtu(mut self, mtu: u16) -> Self {
        self.mtu = mtu;
        self
    }
    
    /// Enable promiscuous mode
    pub fn promiscuous(mut self, enabled: bool) -> Self {
        self.promiscuous = enabled;
        self
    }
    
    /// Enable all multicast
    pub fn all_multicast(mut self, enabled: bool) -> Self {
        self.all_multicast = enabled;
        self
    }
    
    /// Enable RX checksum offload
    pub fn rx_checksum_offload(mut self, enabled: bool) -> Self {
        self.rx_checksum_offload = enabled;
        self
    }
    
    /// Enable TX checksum offload
    pub fn tx_checksum_offload(mut self, enabled: bool) -> Self {
        self.tx_checksum_offload = enabled;
        self
    }
    
    /// Enable TSO offload
    pub fn tso_offload(mut self, enabled: bool) -> Self {
        self.tso_offload = enabled;
        self
    }
    
    /// Enable LRO offload
    pub fn lro_offload(mut self, enabled: bool) -> Self {
        self.lro_offload = enabled;
        self
    }
    
    /// Set RX descriptor count
    pub fn with_rx_desc_count(mut self, count: u16) -> Self {
        self.rx_desc_count = count;
        self
    }
    
    /// Set TX descriptor count
    pub fn with_tx_desc_count(mut self, count: u16) -> Self {
        self.tx_desc_count = count;
        self
    }
    
    /// Set RSS hash functions
    pub fn with_rss_hf(mut self, hf: u64) -> Self {
        self.rss_hf = hf;
        self
    }
    
    /// Set RSS key
    pub fn with_rss_key(mut self, key: Vec<u8>) -> Self {
        self.rss_key = Some(key);
        self
    }
}

/// Queue configuration
#[derive(Debug, Clone)]
pub struct QueueConfig {
    /// Queue size (number of descriptors)
    pub size: u16,
    /// Socket ID for NUMA allocation
    pub socket_id: i32,
    /// RX queue specific config
    pub rx: Option<RxQueueConfig>,
    /// TX queue specific config
    pub tx: Option<TxQueueConfig>,
}

/// RX queue configuration
#[derive(Debug, Clone)]
pub struct RxQueueConfig {
    /// Enable scattered RX
    pub scattered: bool,
    /// RX buffer size
    pub buffer_size: u32,
    /// Prefetch threshold
    pub prefetch_thresh: u8,
    /// Host threshold
    pub host_thresh: u8,
    /// Writeback threshold
    pub writeback_thresh: u8,
}

/// TX queue configuration
#[derive(Debug, Clone)]
pub struct TxQueueConfig {
    /// TX free threshold
    pub free_thresh: u16,
    /// TX RS threshold
    pub rs_thresh: u16,
    /// Prefetch threshold
    pub prefetch_thresh: u8,
    /// Host threshold
    pub host_thresh: u8,
    /// Writeback threshold
    pub writeback_thresh: u8,
}

/// Mempool configuration
#[derive(Debug, Clone)]
pub struct MempoolConfig {
    /// Number of elements in the mempool
    pub num_elements: u32,
    /// Size of each element (mbuf)
    pub element_size: u16,
    /// Cache size per core
    pub cache_size: u32,
    /// Socket ID for NUMA allocation
    pub socket_id: i32,
    /// Private data size per mbuf
    pub priv_size: u16,
    /// Mempool flags
    pub flags: u32,
}

impl Default for MempoolConfig {
    fn default() -> Self {
        Self {
            num_elements: 8192,
            element_size: super::DEFAULT_MBUF_SIZE,
            cache_size: super::DEFAULT_MEMPOOL_CACHE,
            socket_id: 0,
            priv_size: 0,
            flags: 0,
        }
    }
}

impl MempoolConfig {
    /// Set number of elements
    pub fn with_num_elements(mut self, count: u32) -> Self {
        self.num_elements = count;
        self
    }
    
    /// Set element size
    pub fn with_element_size(mut self, size: u16) -> Self {
        self.element_size = size;
        self
    }
    
    /// Set cache size
    pub fn with_cache_size(mut self, size: u32) -> Self {
        self.cache_size = size;
        self
    }
    
    /// Set socket ID
    pub fn with_socket_id(mut self, socket: i32) -> Self {
        self.socket_id = socket;
        self
    }
}

/// DPDK runtime configuration
#[derive(Debug, Clone)]
pub struct DpdkConfig {
    /// EAL configuration
    pub eal: EalConfig,
    /// Default port configuration
    pub port: PortConfig,
    /// Default mempool configuration
    pub mempool: MempoolConfig,
    /// Number of worker threads
    pub worker_threads: usize,
    /// Enable stats collection
    pub enable_stats: bool,
    /// Stats collection interval (ms)
    pub stats_interval_ms: u64,
}

impl Default for DpdkConfig {
    fn default() -> Self {
        Self {
            eal: EalConfig::default(),
            port: PortConfig::default(),
            mempool: MempoolConfig::default(),
            worker_threads: num_cpus::get(),
            enable_stats: true,
            stats_interval_ms: 1000,
        }
    }
}

impl DpdkConfig {
    /// Set EAL configuration
    pub fn with_eal(mut self, eal: EalConfig) -> Self {
        self.eal = eal;
        self
    }
    
    /// Set port configuration
    pub fn with_port(mut self, port: PortConfig) -> Self {
        self.port = port;
        self
    }
    
    /// Set mempool configuration
    pub fn with_mempool(mut self, mempool: MempoolConfig) -> Self {
        self.mempool = mempool;
        self
    }
    
    /// Set worker threads
    pub fn with_worker_threads(mut self, threads: usize) -> Self {
        self.worker_threads = threads;
        self
    }
    
    /// Enable/disable stats
    pub fn with_stats(mut self, enabled: bool) -> Self {
        self.enable_stats = enabled;
        self
    }
    
    /// Set stats interval
    pub fn with_stats_interval(mut self, interval_ms: u64) -> Self {
        self.stats_interval_ms = interval_ms;
        self
    }
}