//! eBPF XDP Program management
//!
//! Load, attach, and manage XDP programs for packet processing in kernel.

use crate::config::{ProgramConfig, xdp_flags};
use crate::error::{XdpError, Result};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::Arc;

#[cfg(feature = "ebpf")]
use aya::{programs::Xdp, Bpf, maps::HashMap as BpfHashMap};
#[cfg(feature = "ebpf")]
use aya::maps::MapData;

/// XDP program action return values
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XdpAction {
    Aborted = 0,
    Drop = 1,
    Pass = 2,
    Tx = 3,
    Redirect = 4,
}

impl From<u32> for XdpAction {
    fn from(val: u32) -> Self {
        match val {
            0 => XdpAction::Aborted,
            1 => XdpAction::Drop,
            2 => XdpAction::Pass,
            3 => XdpAction::Tx,
            4 => XdpAction::Redirect,
            _ => XdpAction::Aborted,
        }
    }
}

/// XDP program wrapper
pub struct XdpProgram {
    #[cfg(feature = "ebpf")]
    program: Option<Xdp>,
    #[cfg(not(feature = "ebpf"))]
    program: Option<()>,
    config: ProgramConfig,
    attached_interface: Mutex<Option<String>>,
    attached_queue: Mutex<Option<u32>>,
    maps: Mutex<HashMap<String, BpfMapWrapper>>,
}

/// BPF map wrapper
struct BpfMapWrapper {
    #[cfg(feature = "ebpf")]
    inner: Box<dyn MapData>,
    #[cfg(not(feature = "ebpf"))]
    inner: (),
    name: String,
}

impl XdpProgram {
    /// Create a new XDP program from ELF file
    pub fn from_file(path: &str, config: ProgramConfig) -> Result<Self> {
        #[cfg(feature = "ebpf")]
        {
            let mut bpf = Bpf::load_file(path)
                .map_err(|e| XdpError::ProgramLoadFailed(format!("Load failed: {}", e)))?;
            
            let program: Xdp = bpf.program_mut(&config.name)
                .ok_or_else(|| XdpError::ProgramNotFound(config.name.clone()))?
                .try_into()
                .map_err(|e| XdpError::ProgramLoadFailed(format!("Program conversion failed: {}", e)))?;
            
            Ok(XdpProgram {
                program: Some(program),
                config,
                attached_interface: Mutex::new(None),
                attached_queue: Mutex::new(None),
                maps: Mutex::new(HashMap::new()),
            })
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
    
    /// Create from inline bytecode
    pub fn from_bytecode(bytecode: &[u8], config: ProgramConfig) -> Result<Self> {
        #[cfg(feature = "ebpf")]
        {
            let mut bpf = Bpf::load(bytecode)
                .map_err(|e| XdpError::ProgramLoadFailed(format!("Load failed: {}", e)))?;
            
            let program: Xdp = bpf.program_mut(&config.name)
                .ok_or_else(|| XdpError::ProgramNotFound(config.name.clone()))?
                .try_into()
                .map_err(|e| XdpError::ProgramLoadFailed(format!("Program conversion failed: {}", e)))?;
            
            Ok(XdpProgram {
                program: Some(program),
                config,
                attached_interface: Mutex::new(None),
                attached_queue: Mutex::new(None),
                maps: Mutex::new(HashMap::new()),
            })
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
    
    /// Attach to interface
    pub fn attach(&self, interface: &str, queue_id: u32, flags: u32) -> Result<()> {
        #[cfg(feature = "ebpf")]
        {
            let mut iface = self.attached_interface.lock();
            let mut queue = self.attached_queue.lock();
            
            if iface.is_some() {
                return Err(XdpError::ProgramLoadFailed("Already attached".into()));
            }
            
            if let Some(program) = &self.program {
                let attach_mode = match self.config.attach_mode.as_str() {
                    "skb" => aya::programs::XdpFlags::SKB_MODE,
                    "hw" => aya::programs::XdpFlags::HW_MODE,
                    _ => aya::programs::XdpFlags::DRV_MODE,
                };
                
                program.attach(interface, attach_mode)
                    .map_err(|e| XdpError::ProgramAttachFailed(format!("Attach failed: {}", e)))?;
            }
            
            *iface = Some(interface.to_string());
            *queue = Some(queue_id);
            Ok(())
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
    
    /// Detach from interface
    pub fn detach(&self) -> Result<()> {
        #[cfg(feature = "ebpf")]
        {
            let mut iface = self.attached_interface.lock();
            
            if let Some(interface) = iface.take() {
                if let Some(program) = &self.program {
                    program.detach(interface)
                        .map_err(|e| XdpError::ProgramDetachFailed(format!("Detach failed: {}", e)))?;
                }
                self.attached_queue.lock().take();
            }
            
            Ok(())
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
    
    /// Get a map by name
    pub fn map(&self, name: &str) -> Option<BpfMap> {
        #[cfg(feature = "ebpf")]
        {
            self.maps.lock().get(name).map(|w| BpfMap {
                name: name.to_string(),
                inner: w.inner.clone(),
            })
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            None
        }
    }
    
    /// Get program configuration
    pub fn config(&self) -> &ProgramConfig {
        &self.config
    }
    
    /// Check if attached
    pub fn is_attached(&self) -> bool {
        self.attached_interface.lock().is_some()
    }
    
    /// Get attached interface
    pub fn attached_interface(&self) -> Option<String> {
        self.attached_interface.lock().clone()
    }
    
    /// Get attached queue
    pub fn attached_queue(&self) -> Option<u32> {
        self.attached_queue.lock().clone()
    }
}

/// BPF map wrapper for userspace access
pub struct BpfMap {
    name: String,
    #[cfg(feature = "ebpf")]
    inner: Box<dyn MapData>,
    #[cfg(not(feature = "ebpf"))]
    inner: (),
}

impl BpfMap {
    /// Get value by key
    pub fn get<K: AsRef<[u8]>, V: Default + bytemuck::Pod>(&self, key: K) -> Result<Option<V>> {
        #[cfg(feature = "ebpf")]
        {
            let key_bytes = key.as_ref();
            let mut value = V::default();
            let mut value_bytes = bytemuck::bytes_of_mut(&mut value);
            
            match self.inner.get(key_bytes, &mut value_bytes) {
                Ok(_) => Ok(Some(value)),
                Err(aya::maps::MapError::KeyNotFound) => Ok(None),
                Err(e) => Err(XdpError::MapError(format!("Map get failed: {}", e))),
            }
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
    
    /// Set value for key
    pub fn set<K: AsRef<[u8]>, V: bytemuck::Pod>(&self, key: K, value: V) -> Result<()> {
        #[cfg(feature = "ebpf")]
        {
            let key_bytes = key.as_ref();
            let value_bytes = bytemuck::bytes_of(&value);
            
            self.inner.set(key_bytes, value_bytes, 0)
                .map_err(|e| XdpError::MapError(format!("Map set failed: {}", e)))
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
    
    /// Delete key
    pub fn delete<K: AsRef<[u8]>>(&self, key: K) -> Result<()> {
        #[cfg(feature = "ebpf")]
        {
            let key_bytes = key.as_ref();
            self.inner.delete(key_bytes)
                .map_err(|e| XdpError::MapError(format!("Map delete failed: {}", e)))
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
    
    /// Iterate over all entries
    pub fn iter(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        #[cfg(feature = "ebpf")]
        {
            let mut entries = Vec::new();
            let mut iter = self.inner.iter();
            
            while let Some(Ok((key, value))) = iter.next() {
                entries.push((key.to_vec(), value.to_vec()));
            }
            
            Ok(entries)
        }
        
        #[cfg(not(feature = "ebpf"))]
        {
            Err(XdpError::XdpNotSupported("ebpf feature required".into()))
        }
    }
}

/// XDP program builder for convenient construction
pub struct XdpProgramBuilder {
    config: ProgramConfig,
}

impl XdpProgramBuilder {
    pub fn new() -> Self {
        Self {
            config: ProgramConfig::default(),
        }
    }
    
    pub fn program_type(mut self, prog_type: impl Into<String>) -> Self {
        self.config.program_type = prog_type.into();
        self
    }
    
    pub fn attach_mode(mut self, mode: impl Into<String>) -> Self {
        self.config.attach_mode = mode.into();
        self
    }
    
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.config.source = Some(source.into());
        self
    }
    
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.config.name = name.into();
        self
    }
    
    pub fn section(mut self, section: impl Into<String>) -> Self {
        self.config.section = section.into();
        self
    }
    
    pub fn map_pin_path(mut self, path: impl Into<String>) -> Self {
        self.config.map_pin_path = Some(path.into());
        self
    }
    
    pub fn build_from_file(self, path: &str) -> Result<XdpProgram> {
        XdpProgram::from_file(path, self.config)
    }
    
    pub fn build_from_bytecode(self, bytecode: &[u8]) -> Result<XdpProgram> {
        XdpProgram::from_bytecode(bytecode, self.config)
    }
}

impl Default for XdpProgramBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Built-in XDP programs
pub mod builtin {
    /// Simple pass-through program (placeholder - replace with actual eBPF bytecode)
    pub const PASS_PROGRAM: &[u8] = &[
        0x7f, 0x45, 0x4c, 0x46, 0x02, 0x01, 0x01, 0x00, // ELF header
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x00, 0xf7, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    
    /// Drop all packets (placeholder - replace with actual eBPF bytecode)
    pub const DROP_PROGRAM: &[u8] = &[
        0x7f, 0x45, 0x4c, 0x46, 0x02, 0x01, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x00, 0xf7, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    
    /// Basic L4 load balancer (placeholder - replace with actual eBPF bytecode)
    pub const LB_PROGRAM: &[u8] = &[
        0x7f, 0x45, 0x4c, 0x46, 0x02, 0x01, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x00, 0xf7, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    
    /// TLS record parser (placeholder - replace with actual eBPF bytecode)
    pub const TLS_PROGRAM: &[u8] = &[
        0x7f, 0x45, 0x4c, 0x46, 0x02, 0x01, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x00, 0xf7, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_xdp_action() {
        assert_eq!(XdpAction::from(0), XdpAction::Aborted);
        assert_eq!(XdpAction::from(1), XdpAction::Drop);
        assert_eq!(XdpAction::from(2), XdpAction::Pass);
        assert_eq!(XdpAction::from(3), XdpAction::Tx);
        assert_eq!(XdpAction::from(4), XdpAction::Redirect);
    }
    
    #[test]
    fn test_program_builder() {
        let builder = XdpProgramBuilder::new()
            .name("test")
            .attach_mode("drv")
            .section("xdp");
        assert_eq!(builder.config.name, "test");
        assert_eq!(builder.config.attach_mode, "drv");
        assert_eq!(builder.config.section, "xdp");
    }
}