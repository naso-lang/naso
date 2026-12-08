//! Error types for XDP/AF_XDP integration

use thiserror::Error;

/// XDP-specific errors
#[derive(Error, Debug)]
pub enum XdpError {
    /// AF_XDP not available
    #[error("AF_XDP not available: {0}")]
    AfXdpNotAvailable(String),
    
    /// XDP not supported
    #[error("XDP not supported: {0}")]
    XdpNotSupported(String),
    
    /// Interface not found
    #[error("Interface {0} not found")]
    InterfaceNotFound(String),
    
    /// Interface already in use
    #[error("Interface {0} already in use")]
    InterfaceInUse(String),
    
    /// UMEM creation failed
    #[error("UMEM creation failed: {0}")]
    UmemCreationFailed(String),
    
    /// UMEM not found
    #[error("UMEM {0} not found")]
    UmemNotFound(String),
    
    /// Socket creation failed
    #[error("Socket creation failed: {0}")]
    SocketCreationFailed(String),
    
    /// Socket bind failed
    #[error("Socket bind failed for queue {0}: {1}")]
    SocketBindFailed(u32, String),
    
    /// Socket not bound
    #[error("Socket not bound to queue {0}")]
    SocketNotBound(u32),
    
    /// Ring setup failed
    #[error("Ring setup failed: {0}")]
    RingSetupFailed(String),
    
    /// Ring full
    #[error("Ring {0} full")]
    RingFull(String),
    
    /// Ring empty
    #[error("Ring {0} empty")]
    RingEmpty(String),
    
    /// Program load failed
    #[error("Program load failed: {0}")]
    ProgramLoadFailed(String),
    
    /// Program attach failed
    #[error("Program attach failed: {0}")]
    ProgramAttachFailed(String),
    
    /// Program detach failed
    #[error("Program detach failed: {0}")]
    ProgramDetachFailed(String),
    
    /// Program not found
    #[error("Program {0} not found")]
    ProgramNotFound(String),
    
    /// Map operation failed
    #[error("Map operation failed: {0}")]
    MapError(String),
    
    /// Map not found
    #[error("Map {0} not found")]
    MapNotFound(String),
    
    /// Invalid configuration
    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),
    
    /// Permission denied
    #[error("Permission denied: {0} (need CAP_BPF, CAP_NET_ADMIN, CAP_SYS_ADMIN)")]
    PermissionDenied(String),
    
    /// Kernel version too old
    #[error("Kernel version too old: need 5.4+ for AF_XDP, 5.8+ for XDP features")]
    KernelTooOld,
    
    /// BPF syscall error
    #[error("BPF syscall error: {0}")]
    BpfSyscallError(i32),
    
    /// IO error
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
    
    /// Nix error
    #[error("Nix error: {0}")]
    NixError(#[from] nix::Error),
    
    /// AYA error
    #[error("AYA error: {0}")]
    AyaError(String),
    
    /// Serialization error
    #[error("Serialization error: {0}")]
    SerdeError(#[from] serde_json::Error),
    
    /// Load balancer error
    #[error("Load balancer error: {0}")]
    LoadBalancerError(String),
    
    /// TLS offload error
    #[error("TLS offload error: {0}")]
    TlsOffloadError(String),
    
    /// Congestion control error
    #[error("Congestion control error: {0}")]
    CongestionError(String),
    
    /// Async integration error
    #[error("Async integration error: {0}")]
    AsyncIntegrationError(String),
    
    /// FFI error
    #[error("FFI error: {0}")]
    FfiError(String),
    
    /// Generic error
    #[error("{0}")]
    Other(String),
}

/// Result type for XDP operations
pub type Result<T> = std::result::Result<T, XdpError>;

impl XdpError {
    /// Create a new syscall error from errno
    pub fn from_errno(errno: i32) -> Self {
        match errno {
            libc::EPERM => XdpError::PermissionDenied("Operation not permitted".into()),
            libc::ENOENT => XdpError::Other("No such file or directory".into()),
            libc::EINVAL => XdpError::InvalidConfig("Invalid argument".into()),
            libc::ENOMEM => XdpError::Other("Out of memory".into()),
            libc::EBUSY => XdpError::InterfaceInUse("Device or resource busy".into()),
            libc::EEXIST => XdpError::Other("File exists".into()),
            libc::ENOPROTOOPT => XdpError::XdpNotSupported("Protocol not available".into()),
            libc::EOPNOTSUPP => XdpError::XdpNotSupported("Operation not supported".into()),
            _ => XdpError::BpfSyscallError(errno),
        }
    }
    
    /// Check if error is retryable
    pub fn is_retryable(&self) -> bool {
        match self {
            XdpError::RingFull(_) => true,
            XdpError::BpfSyscallError(e) if *e == libc::EAGAIN || *e == libc::EWOULDBLOCK => true,
            _ => false,
        }
    }
    
    /// Check if error is fatal
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            XdpError::AfXdpNotAvailable(_) |
            XdpError::XdpNotSupported(_) |
            XdpError::InterfaceNotFound(_) |
            XdpError::UmemCreationFailed(_) |
            XdpError::SocketCreationFailed(_) |
            XdpError::ProgramLoadFailed(_) |
            XdpError::PermissionDenied(_) |
            XdpError::KernelTooOld |
            XdpError::InvalidConfig(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_error_display() {
        let err = XdpError::AfXdpNotAvailable("test".into());
        assert!(err.to_string().contains("AF_XDP not available"));
    }
    
    #[test]
    fn test_retryable() {
        assert!(XdpError::RingFull("test".into()).is_retryable());
        assert!(!XdpError::AfXdpNotAvailable("test".into()).is_retryable());
    }
    
    #[test]
    fn test_fatal() {
        assert!(XdpError::AfXdpNotAvailable("test".into()).is_fatal());
        assert!(XdpError::InvalidConfig("test".into()).is_fatal());
        assert!(!XdpError::RingFull("test".into()).is_fatal());
    }
}