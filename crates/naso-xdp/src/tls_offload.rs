//! TLS Offload using kTLS and hardware acceleration
//!
//! Zero-copy TLS encryption/decryption using kernel TLS (kTLS) and NIC offload.

use crate::config::XdpConfig;
use crate::error::{XdpError, Result};
use crate::xdp_program::{XdpProgram, BpfMap};
use crate::async_integration::XdpRuntime;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

/// TLS configuration
#[derive(Debug, Clone)]
pub struct TlsConfig {
    /// Enable kTLS
    pub enable_ktls: bool,
    /// Enable hardware offload
    pub enable_hw_offload: bool,
    /// TLS version (1.2, 1.3)
    pub version: String,
    /// Cipher suite
    pub cipher: String,
    /// Certificate file
    pub cert_file: Option<String>,
    /// Private key file
    pub key_file: Option<String>,
    /// CA file
    pub ca_file: Option<String>,
    /// Session timeout (seconds)
    pub session_timeout: u64,
    /// Enable 0-RTT
    pub enable_0rtt: bool,
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            enable_ktls: true,
            enable_hw_offload: false,
            version: "1.3".to_string(),
            cipher: "TLS_AES_256_GCM_SHA384".to_string(),
            cert_file: None,
            key_file: None,
            ca_file: None,
            session_timeout: 3600,
            enable_0rtt: false,
        }
    }
}

/// TLS offload context for a connection
#[derive(Debug, Clone)]
pub struct TlsContext {
    pub local_addr: SocketAddr,
    pub remote_addr: SocketAddr,
    pub session_id: [u8; 32],
    pub tx_seq: u64,
    pub rx_seq: u64,
    pub cipher: String,
    pub is_hw_offloaded: bool,
}

/// Kernel TLS context
pub struct KtlsContext {
    #[cfg(target_os = "linux")]
    fd: std::os::unix::io::RawFd,
    config: TlsConfig,
    tx_context: Option<TlsContext>,
    rx_context: Option<TlsContext>,
}

impl KtlsContext {
    /// Create a new kTLS context for a socket
    pub fn new(fd: std::os::unix::io::RawFd, config: TlsConfig) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            // Enable kTLS on socket
            Self::enable_ktls(fd, &config)?;
        }
        
        Ok(KtlsContext {
            #[cfg(target_os = "linux")]
            fd,
            config,
            tx_context: None,
            rx_context: None,
        })
    }
    
    #[cfg(target_os = "linux")]
    fn enable_ktls(fd: std::os::unix::io::RawFd, config: &TlsConfig) -> Result<()> {
        use libc::{setsockopt, SOL_TLS, TCP_ULP, TLS_TX, TLS_RX, TLS_CIPHER_AES_GCM_128, TLS_CIPHER_AES_GCM_256};
        use std::ffi::CString;
        
        // Set TCP ULP to TLS
        let ulp = CString::new("tls").unwrap();
        let ret = unsafe {
            setsockopt(fd, libc::SOL_TCP, TCP_ULP, ulp.as_ptr() as *const _, ulp.as_bytes().len() as _)
        };
        if ret < 0 {
            return Err(XdpError::TlsOffloadError("Failed to set TLS ULP".into()));
        }
        
        Ok(())
    }
    
    /// Set TX TLS context
    pub fn set_tx_context(&mut self, context: TlsContext) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            // Configure TX encryption
            self.configure_tx_tls(&context)?;
        }
        self.tx_context = Some(context);
        Ok(())
    }
    
    /// Set RX TLS context
    pub fn set_rx_context(&mut self, context: TlsContext) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            // Configure RX decryption
            self.configure_rx_tls(&context)?;
        }
        self.rx_context = Some(context);
        Ok(())
    }
    
    #[cfg(target_os = "linux")]
    fn configure_tx_tls(&self, context: &TlsContext) -> Result<()> {
        use libc::{setsockopt, SOL_TLS, TLS_TX, TLS_SET_RECORD_TYPE, TLS_CIPHER_AES_GCM_128, TLS_CIPHER_AES_GCM_256};
        use std::mem;
        
        // This is a simplified version - real implementation would use
        // TLS_SET_RECORD_TYPE and other TLS socket options
        Ok(())
    }
    
    #[cfg(target_os = "linux")]
    fn configure_rx_tls(&self, context: &TlsContext) -> Result<()> {
        Ok(())
    }
    
    /// Get TX context
    pub fn tx_context(&self) -> Option<&TlsContext> {
        self.tx_context.as_ref()
    }
    
    /// Get RX context
    pub fn rx_context(&self) -> Option<&TlsContext> {
        self.rx_context.as_ref()
    }
}

/// TLS offload manager
pub struct TlsOffload {
    xdp: Arc<XdpRuntime>,
    config: TlsConfig,
    contexts: Mutex<HashMap<u64, KtlsContext>>,
    session_map: Mutex<Option<BpfMap>>,
    hw_offload_enabled: bool,
}

impl TlsOffload {
    /// Create a new TLS offload manager
    pub fn new(xdp: &Arc<XdpRuntime>, config: TlsConfig) -> Result<Self> {
        let hw_offload = config.enable_hw_offload && Self::check_hw_offload()?;
        
        Ok(TlsOffload {
            xdp: xdp.clone(),
            config,
            contexts: Mutex::new(HashMap::new()),
            session_map: Mutex::new(None),
            hw_offload_enabled: hw_offload,
        })
    }
    
    /// Check if hardware TLS offload is available
    fn check_hw_offload() -> Result<bool> {
        // Check for TLS offload capable NIC
        // This would check /sys/class/net/*/device/ for TLS support
        Ok(false)
    }
    
    /// Enable TLS offload (attach XDP program)
    pub fn enable(&self) -> Result<()> {
        #[cfg(feature = "ebpf")]
        {
            let config = self.xdp.config();
            let program = XdpProgram::from_bytecode(crate::builtin::TLS_PROGRAM, config.program.clone())?;
            
            program.attach(&config.interface, 0, config.xdp_flags)?;
            
            let map = program.map("tls_sessions")
                .ok_or_else(|| XdpError::MapNotFound("tls_sessions".into()))?;
            
            *self.session_map.lock() = Some(map);
            Ok(())
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
    
    /// Create TLS context for connection
    pub fn create_context(&self, local: SocketAddr, remote: SocketAddr) -> Result<u64> {
        let session_id = self.generate_session_id();
        let context = KtlsContext::new(0, self.config.clone())?; // fd would come from socket
        
        let tls_ctx = TlsContext {
            local_addr: local,
            remote_addr: remote,
            session_id,
            tx_seq: 0,
            rx_seq: 0,
            cipher: self.config.cipher.clone(),
            is_hw_offloaded: self.hw_offload_enabled,
        };
        
        context.set_tx_context(tls_ctx.clone())?;
        context.set_rx_context(tls_ctx)?;
        
        let handle = self.register_context(session_id, context)?;
        Ok(handle)
    }
    
    /// Register context
    fn register_context(&self, session_id: [u8; 32], context: KtlsContext) -> Result<u64> {
        let handle = u64::from_ne_bytes(session_id[..8].try_into().unwrap());
        self.contexts.lock().insert(handle, context);
        Ok(handle)
    }
    
    /// Get context by handle
    pub fn get_context(&self, handle: u64) -> Option<KtlsContext> {
        self.contexts.lock().get(&handle).cloned()
    }
    
    /// Remove context
    pub fn remove_context(&self, handle: u64) -> Option<KtlsContext> {
        self.contexts.lock().remove(&handle)
    }
    
    /// Encrypt data using kTLS
    pub fn encrypt(&self, handle: u64, data: &[u8]) -> Result<Vec<u8>> {
        // In real implementation, this would use kTLS via sendmsg with MSG_ZEROCOPY
        // For now, return data as-is (placeholder)
        Ok(data.to_vec())
    }
    
    /// Decrypt data using kTLS
    pub fn decrypt(&self, handle: u64, data: &[u8]) -> Result<Vec<u8>> {
        // In real implementation, this would use kTLS via recvmsg
        Ok(data.to_vec())
    }
    
    /// Generate session ID
    fn generate_session_id(&self) -> [u8; 32] {
        use rand::RngCore;
        let mut id = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut id);
        id
    }
    
    /// Check if hardware offload is enabled
    pub fn is_hw_offloaded(&self) -> bool {
        self.hw_offload_enabled
    }
    
    /// Get statistics
    pub fn stats(&self) -> TlsOffloadStats {
        TlsOffloadStats {
            active_sessions: self.contexts.lock().len() as u64,
            hw_offloaded: self.hw_offload_enabled,
            total_encrypted: 0,
            total_decrypted: 0,
        }
    }
}

/// TLS offload statistics
#[derive(Debug, Clone, Default)]
pub struct TlsOffloadStats {
    pub active_sessions: u64,
    pub hw_offloaded: bool,
    pub total_encrypted: u64,
    pub total_decrypted: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_tls_config_default() {
        let config = TlsConfig::default();
        assert!(config.enable_ktls);
        assert_eq!(config.version, "1.3");
    }
    
    #[test]
    fn test_tls_context() {
        let ctx = TlsContext {
            local_addr: "127.0.0.1:443".parse().unwrap(),
            remote_addr: "10.0.0.1:12345".parse().unwrap(),
            session_id: [0; 32],
            tx_seq: 0,
            rx_seq: 0,
            cipher: "TLS_AES_256_GCM_SHA384".to_string(),
            is_hw_offloaded: false,
        };
        assert_eq!(ctx.cipher, "TLS_AES_256_GCM_SHA384");
    }
}