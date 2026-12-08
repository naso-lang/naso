//! DPDK Environment Abstraction Layer (EAL) Initialization
//!
//! Handles DPDK EAL initialization with support for hugepages, core masks,
//! memory channels, and PCI device allow/deny lists.

use crate::config::{EalConfig, HugepageConfig};
use crate::error::{DpdkError, Result};
use parking_lot::Mutex;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::sync::Once;

static EAL_INITIALIZED: Once = Once::new();
static EAL_INSTANCE: Mutex<Option<Eal>> = Mutex::new(None);

/// DPDK EAL wrapper providing safe initialization and cleanup
pub struct Eal {
    config: EalConfig,
    argc: i32,
    argv_ptrs: *mut *mut c_char, // Raw pointer to argv array
    _argv_strings: Vec<CString>, // Keep CStrings alive
}

unsafe impl Send for Eal {}
unsafe impl Sync for Eal {}

impl Clone for Eal {
    fn clone(&self) -> Self {
        // Clone the Eal instance - we copy the config and re-initialize argv_ptrs
        // Note: This creates a new Eal instance pointing to the same global state
        Self {
            config: self.config.clone(),
            argc: self.argc,
            argv_ptrs: self.argv_ptrs,
            _argv_strings: self._argv_strings.clone(),
        }
    }
}

impl Eal {
    /// Initialize EAL with the given configuration
    ///
    /// # Safety
    /// This function calls `rte_eal_init` which modifies global process state.
    /// Must be called only once per process.
    pub fn new(config: EalConfig) -> Result<Self> {
        let mut result = Err(DpdkError::EalInitFailed("EAL already initialized".into()));
        
        EAL_INITIALIZED.call_once(|| {
            match Self::init_internal(config.clone()) {
                Ok(eal) => {
                    *EAL_INSTANCE.lock() = Some(eal);
                    result = Ok(());
                }
                Err(e) => result = Err(e),
            }
        });
        
        result?;
        
        // Return the initialized instance (singleton pattern)
        // We can't easily clone due to raw pointers, so return the first instance
        // The global instance is stored in EAL_INSTANCE
        Ok(EAL_INSTANCE.lock().as_ref().unwrap().clone())
    }
    
    fn init_internal(config: EalConfig) -> Result<Eal> {
        let mut args = vec!["naso-dpdk".to_string()];
        
        // Hugepage configuration
        if let Some(hugepages) = &config.hugepages {
            match hugepages {
                HugepageConfig::Dir(dir) => {
                    args.push("--huge-dir".to_string());
                    args.push(dir.to_string_lossy().into_owned());
                }
                HugepageConfig::Files(files) => {
                    for file in files {
                        args.push("--file-prefix".to_string());
                        args.push(file.clone());
                    }
                }
            }
        }
        
        if config.no_huge {
            args.push("--no-huge".to_string());
        }
        
        if config.no_pci {
            args.push("--no-pci".to_string());
        }
        
        if let Some(coremask) = config.coremask {
            args.push("-c".to_string());
            args.push(format!("{:x}", coremask));
        } else if let Some(corelist) = config.corelist {
            args.push("-l".to_string());
            args.push(corelist);
        }
        
        if let Some(memory_channels) = config.memory_channels {
            args.push("-n".to_string());
            args.push(memory_channels.to_string());
        }
        
        if let Some(socket_mem) = config.socket_mem {
            args.push("--socket-mem".to_string());
            args.push(socket_mem);
        }
        
        if let Some(hugepage_sizes) = config.hugepage_sizes {
            for size in hugepage_sizes {
                args.push("--hugepage-sizes".to_string());
                args.push(size);
            }
        }
        
        if let Some(pci_allow) = config.pci_allow {
            for pci in pci_allow {
                args.push("-a".to_string());
                args.push(pci);
            }
        }
        
        if let Some(pci_deny) = config.pci_deny {
            for pci in pci_deny {
                args.push("-b".to_string());
                args.push(pci);
            }
        }
        
        // Log level
        if let Some(log_level) = config.log_level {
            args.push("--log-level".to_string());
            args.push(log_level);
        }
        
        // Convert to C strings
        let argv_strings: Vec<CString> = args.iter()
            .map(|s| CString::new(s.as_str()).unwrap())
            .collect();
        
        let argv_ptrs: Vec<*mut c_char> = argv_strings.iter()
            .map(|s| s.as_ptr() as *mut c_char)
            .collect();
        
        let argc = argv_ptrs.len() as i32;
        
        // Create a boxed slice and leak it to get a stable pointer
        let argv_boxed: Box<[*mut c_char]> = argv_ptrs.into_boxed_slice();
        let argv_raw = Box::into_raw(argv_boxed) as *mut *mut c_char;
        
        // Initialize EAL
        #[cfg(feature = "dpdk")]
        {
            let ret = unsafe { dpdk_sys::rte_eal_init(argc, argv_raw as *mut _) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                // Clean up the leaked memory on error
                unsafe { drop(Box::from_raw(argv_raw)) };
                return Err(DpdkError::EalInitFailed(format!("rte_eal_init failed: {}", err)));
            }
            
            // Verify initialization
            let initialized = unsafe { dpdk_sys::rte_eal_process_type() };
            if initialized == dpdk_sys::rte_proc_type_t_RTE_PROC_INVALID {
                unsafe { drop(Box::from_raw(argv_raw)) };
                return Err(DpdkError::EalInitFailed("EAL initialized but process type invalid".into()));
            }
        }
        
        Ok(Eal {
            config,
            argc,
            argv_ptrs: argv_raw,
            _argv_strings: argv_strings,
        })
    }
    
    /// Get the EAL configuration
    pub fn config(&self) -> &EalConfig {
        &self.config
    }
    
    /// Get the process type (primary/secondary/auto)
    #[cfg(feature = "dpdk")]
    pub fn process_type(&self) -> dpdk_sys::rte_proc_type_t {
        unsafe { dpdk_sys::rte_eal_process_type() }
    }
    
    /// Get the number of logical cores detected by EAL
    #[cfg(feature = "dpdk")]
    pub fn lcore_count(&self) -> u32 {
        unsafe { dpdk_sys::rte_lcore_count() }
    }
    
    /// Get the ID of the current logical core
    #[cfg(feature = "dpdk")]
    pub fn lcore_id(&self) -> u32 {
        unsafe { dpdk_sys::rte_lcore_id() }
    }
    
    /// Get the socket ID of the current logical core
    #[cfg(feature = "dpdk")]
    pub fn lcore_socket_id(&self) -> u32 {
        unsafe { dpdk_sys::rte_lcore_socket_id() }
    }
    
    /// Check if a logical core is enabled
    #[cfg(feature = "dpdk")]
    pub fn lcore_is_enabled(&self, lcore_id: u32) -> bool {
        unsafe { dpdk_sys::rte_lcore_is_enabled(lcore_id) != 0 }
    }
    
    /// Get the main logical core ID
    #[cfg(feature = "dpdk")]
    pub fn get_main_lcore(&self) -> u32 {
        unsafe { dpdk_sys::rte_get_main_lcore() }
    }
}

impl Drop for Eal {
    fn drop(&mut self) {
        // Clean up argv_raw
        if !self.argv_ptrs.is_null() {
            // Convert the pointer back to a boxed slice and drop it
            // We need to reconstruct the Box from the raw pointer
            let ptr = self.argv_ptrs;
            let len = self.argc as usize;
            let slice_ptr = std::ptr::slice_from_raw_parts_mut(ptr, len);
            unsafe { drop(Box::from_raw(slice_ptr)) };
        }
        
        // EAL cleanup is process-global, only clean up if we're the primary
        #[cfg(feature = "dpdk")]
        {
            if self.process_type() == dpdk_sys::rte_proc_type_t_RTE_PROC_PRIMARY {
                unsafe { dpdk_sys::rte_eal_cleanup() };
            }
        }
    }
}

/// Reference to the initialized EAL instance
struct EalInstanceRef;

impl EalInstanceRef {
    /// Get a reference to the initialized EAL
    pub fn get() -> Option<impl std::ops::Deref<Target = Eal>> {
        EAL_INSTANCE.lock().as_ref().map(|_| EalRef)
    }
}

struct EalRef;

impl std::ops::Deref for EalRef {
    type Target = Eal;
    
    fn deref(&self) -> &Self::Target {
        // This is safe because EAL_INSTANCE is only set once during initialization
        // and never cleared until process exit
        unsafe { &*EAL_INSTANCE.lock().as_ref().unwrap() }
    }
}

/// Get the global EAL instance if initialized
pub fn get_eal() -> Option<impl std::ops::Deref<Target = Eal>> {
    EalInstanceRef::get()
}

/// Check if EAL is initialized
pub fn is_eal_initialized() -> bool {
    EAL_INSTANCE.lock().is_some()
}

/// Initialize EAL with default configuration
pub fn init_default() -> Result<()> {
    Eal::new(EalConfig::default()).map(|_| ())
}

/// Initialize EAL for secondary process
#[cfg(feature = "dpdk")]
pub fn init_secondary() -> Result<()> {
    let args = vec!["naso-dpdk", "--proc-type=secondary"];
    let argv_strings: Vec<CString> = args.iter()
        .map(|s| CString::new(*s).unwrap())
        .collect();
    let argv: Vec<*mut c_char> = argv_strings.iter()
        .map(|s| s.as_ptr() as *mut c_char)
        .collect();
    
    let ret = unsafe { dpdk_sys::rte_eal_init(args.len() as i32, argv.as_ptr() as *mut _) };
    if ret < 0 {
        return Err(DpdkError::EalInitFailed("Secondary EAL init failed".into()));
    }
    Ok(())
}

/// Get DPDK version string
#[cfg(feature = "dpdk")]
pub fn version() -> &'static str {
    unsafe {
        let ptr = dpdk_sys::rte_version();
        CStr::from_ptr(ptr).to_str().unwrap_or("unknown")
    }
}

#[cfg(not(feature = "dpdk"))]
pub fn version() -> &'static str {
    "dpdk feature not enabled"
}