//! Error types for DPDK integration

use thiserror::Error;

/// DPDK-specific errors
#[derive(Error, Debug)]
pub enum DpdkError {
    /// EAL initialization failed
    #[error("EAL initialization failed: {0}")]
    EalInitFailed(String),
    
    /// EAL already initialized
    #[error("EAL already initialized")]
    EalAlreadyInitialized,
    
    /// EAL not initialized
    #[error("EAL not initialized")]
    EalNotInitialized,
    
    /// Invalid configuration
    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),
    
    /// Port not found
    #[error("Port {0} not found")]
    PortNotFound(u16),
    
    /// Port already configured
    #[error("Port {0} already configured")]
    PortAlreadyConfigured(u16),
    
    /// Port not started
    #[error("Port {0} not started")]
    PortNotStarted(u16),
    
    /// Port start failed
    #[error("Port {0} start failed: {1}")]
    PortStartFailed(u16, String),
    
    /// Port stop failed
    #[error("Port {0} stop failed: {1}")]
    PortStopFailed(u16, String),
    
    /// Queue setup failed
    #[error("Queue setup failed for port {0}, queue {1}: {2}")]
    QueueSetupFailed(u16, u16, String),
    
    /// Mempool creation failed
    #[error("Mempool creation failed: {0}")]
    MempoolCreationFailed(String),
    
    /// Mempool not found
    #[error("Mempool {0} not found")]
    MempoolNotFound(String),
    
    /// Mempool exhausted
    #[error("Mempool {0} exhausted")]
    MempoolExhausted(String),
    
    /// Ring creation failed
    #[error("Ring creation failed: {0}")]
    RingCreationFailed(String),
    
    /// Ring full
    #[error("Ring {0} full")]
    RingFull(String),
    
    /// Ring empty
    #[error("Ring {0} empty")]
    RingEmpty(String),
    
    /// Packet allocation failed
    #[error("Packet allocation failed: {0}")]
    PacketAllocationFailed(String),
    
    /// Packet transmission failed
    #[error("Packet transmission failed: {0}")]
    PacketTransmissionFailed(String),
    
    /// Packet reception failed
    #[error("Packet reception failed: {0}")]
    PacketReceptionFailed(String),
    
    /// Invalid packet
    #[error("Invalid packet: {0}")]
    InvalidPacket(String),
    
    /// Buffer too small
    #[error("Buffer too small: need {0}, have {1}")]
    BufferTooSmall(usize, usize),
    
    /// Feature not enabled
    #[error("Feature not enabled: {0}")]
    FeatureNotEnabled(String),
    
    /// DPDK syscall error
    #[error("DPDK syscall error: {0}")]
    SyscallError(i32),
    
    /// NUMA error
    #[error("NUMA error: {0}")]
    NumaError(String),
    
    /// PCI device error
    #[error("PCI device error: {0}")]
    PciError(String),
    
    /// Link status error
    #[error("Link status error on port {0}: {1}")]
    LinkStatusError(u16, String),
    
    /// Statistics error
    #[error("Statistics error: {0}")]
    StatsError(String),
    
    /// Async runtime integration error
    #[error("Async integration error: {0}")]
    AsyncIntegrationError(String),
    
    /// FFI error
    #[error("FFI error: {0}")]
    FfiError(String),
    
    /// IO error
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
    
    /// Nix error
    #[error("Nix error: {0}")]
    NixError(#[from] nix::Error),
    
    /// Parse error
    #[error("Parse error: {0}")]
    ParseError(String),
    
    /// Generic error
    #[error("{0}")]
    Other(String),
}

/// Result type for DPDK operations
pub type Result<T> = std::result::Result<T, DpdkError>;

impl DpdkError {
    /// Create a new syscall error from errno
    pub fn from_errno(errno: i32) -> Self {
        DpdkError::SyscallError(errno)
    }
    
    /// Check if error is retryable
    pub fn is_retryable(&self) -> bool {
        match self {
            DpdkError::MempoolExhausted(_) => true,
            DpdkError::RingFull(_) => true,
            DpdkError::PacketAllocationFailed(_) => true,
            DpdkError::SyscallError(e) if *e == libc::EAGAIN || *e == libc::EWOULDBLOCK => true,
            _ => false,
        }
    }
    
    /// Check if error is fatal
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            DpdkError::EalInitFailed(_) |
            DpdkError::EalAlreadyInitialized |
            DpdkError::InvalidConfig(_) |
            DpdkError::PortNotFound(_) |
            DpdkError::MempoolCreationFailed(_) |
            DpdkError::RingCreationFailed(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_error_display() {
        let err = DpdkError::EalInitFailed("test".into());
        assert!(err.to_string().contains("EAL initialization failed"));
    }
    
    #[test]
    fn test_retryable() {
        assert!(DpdkError::MempoolExhausted("test".into()).is_retryable());
        assert!(DpdkError::RingFull("test".into()).is_retryable());
        assert!(!DpdkError::EalInitFailed("test".into()).is_retryable());
    }
    
    #[test]
    fn test_fatal() {
        assert!(DpdkError::EalInitFailed("test".into()).is_fatal());
        assert!(DpdkError::InvalidConfig("test".into()).is_fatal());
        assert!(!DpdkError::MempoolExhausted("test".into()).is_fatal());
    }
}