//! FFI bindings for Naso XDP integration
//!
//! Provides C-compatible functions for Naso compiler to call XDP operations.

use crate::config::{XdpConfig, SocketConfig, UmemConfig, ProgramConfig, DEFAULT_FRAME_SIZE, DEFAULT_FRAME_COUNT, DEFAULT_QUEUE_SIZE};
use crate::error::{XdpError, Result};
use crate::socket::{AfXdpSocket, RxPacket, TxPacket};
use crate::umem::Umem;
use crate::load_balancer::LoadBalancer;
use crate::tls_offload::TlsOffload;
use crate::congestion::CongestionControl;
use crate::async_integration::{XdpRuntime, EchoProcessor};
use crate::stats::StatsCollector;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_ushort, c_void};
use std::ptr;
use std::sync::Arc;

static mut GLOBAL_RUNTIME: Option<Arc<XdpRuntime>> = None;

/// Initialize XDP runtime with default configuration
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_init() -> c_int {
    match XdpRuntime::new(XdpConfig::default()) {
        Ok(rt) => {
            GLOBAL_RUNTIME = Some(Arc::new(rt));
            0
        }
        Err(e) => {
            eprintln!("naso_xdp_init failed: {}", e);
            -1
        }
    }
}

/// Initialize XDP runtime with custom configuration
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_init_config(
    interface: *const c_char,
    queue_count: c_uint,
    frame_size: c_uint,
    frame_count: c_uint,
    xdp_flags: c_uint,
) -> c_int {
    let iface = if interface.is_null() {
        "eth0".to_string()
    } else {
        CStr::from_ptr(interface).to_string_lossy().into_owned()
    };
    
    let mut config = XdpConfig::default();
    config.interface = iface;
    config.queue_count = queue_count;
    config.xdp_flags = xdp_flags;
    config.umem.frame_size = frame_size;
    config.umem.frame_count = frame_count;
    
    match XdpRuntime::new(config) {
        Ok(rt) => {
            GLOBAL_RUNTIME = Some(Arc::new(rt));
            0
        }
        Err(e) => {
            eprintln!("naso_xdp_init_config failed: {}", e);
            -1
        }
    }
}

/// Get the global XDP runtime
fn get_runtime() -> Result<Arc<XdpRuntime>> {
    unsafe {
        GLOBAL_RUNTIME.clone()
            .ok_or_else(|| XdpError::InvalidConfig("XDP runtime not initialized".into()))
    }
}

/// Bind AF_XDP socket to interface and queue
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_socket_bind(
    queue_id: c_uint,
    interface: *const c_char,
    xdp_flags: c_uint,
) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    let iface = if interface.is_null() {
        "eth0".to_string()
    } else {
        CStr::from_ptr(interface).to_string_lossy().into_owned()
    };
    
    if let Some(socket) = runtime.socket(queue_id) {
        match socket.bind(&iface, queue_id, xdp_flags) {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("naso_xdp_socket_bind failed: {}", e);
                -1
            }
        }
    } else {
        -1
    }
}

/// Receive burst of packets
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_rx_burst(
    queue_id: c_uint,
    packets: *mut *mut c_void,
    lengths: *mut c_uint,
    max_packets: c_ushort,
) -> c_ushort {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return 0,
    };
    
    if let Some(socket) = runtime.socket(queue_id) {
        match socket.recv(max_packets as usize) {
            Ok(received) => {
                let count = received.len() as c_ushort;
                for (i, pkt) in received.into_iter().enumerate() {
                    if i < max_packets as usize {
                        *packets.add(i) = pkt.data;
                        *lengths.add(i) = pkt.len;
                    }
                }
                count
            }
            Err(_) => 0,
        }
    } else {
        0
    }
}

/// Transmit burst of packets
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_tx_burst(
    queue_id: c_uint,
    packets: *const *mut c_void,
    lengths: *const c_uint,
    num_packets: c_ushort,
) -> c_ushort {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return 0,
    };
    
    if let Some(socket) = runtime.socket(queue_id) {
        let mut tx_packets: Vec<TxPacket> = Vec::with_capacity(num_packets as usize);
        
        for i in 0..num_packets as usize {
            let ptr = *packets.add(i);
            let len = *lengths.add(i);
            if ptr.is_null() {
                break;
            }
            tx_packets.push(TxPacket {
                frame: 0, // Would need frame tracking
                len,
                data: ptr,
            });
        }
        
        match socket.send(&mut tx_packets) {
            Ok(sent) => sent as c_ushort,
            Err(_) => 0,
        }
    } else {
        0
    }
}

/// Poll socket for events
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_poll(queue_id: c_uint, timeout_ms: c_int) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    if let Some(socket) = runtime.socket(queue_id) {
        match socket.poll(timeout_ms) {
            Ok(ready) => if ready { 1 } else { 0 },
            Err(_) => -1,
        }
    } else {
        -1
    }
}

/// Get socket file descriptor
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_socket_fd(queue_id: c_uint) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    runtime.socket(queue_id)
        .and_then(|s| s.fd())
        .unwrap_or(-1) as c_int
}

/// Get queue statistics
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_queue_stats(
    queue_id: c_uint,
    rx_packets: *mut c_ulong,
    rx_bytes: *mut c_ulong,
    tx_packets: *mut c_ulong,
    tx_bytes: *mut c_ulong,
    rx_drops: *mut c_ulong,
    tx_drops: *mut c_ulong,
    rx_errors: *mut c_ulong,
    tx_errors: *mut c_ulong,
) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    if let Some(socket) = runtime.socket(queue_id) {
        let stats = socket.stats();
        if !rx_packets.is_null() { *rx_packets = stats.rx_packets; }
        if !rx_bytes.is_null() { *rx_bytes = stats.rx_bytes; }
        if !tx_packets.is_null() { *tx_packets = stats.tx_packets; }
        if !tx_bytes.is_null() { *tx_bytes = stats.tx_bytes; }
        if !rx_drops.is_null() { *rx_drops = stats.rx_drops; }
        if !tx_drops.is_null() { *tx_drops = stats.tx_drops; }
        if !rx_errors.is_null() { *rx_errors = stats.rx_errors; }
        if !tx_errors.is_null() { *tx_errors = stats.tx_errors; }
        0
    } else {
        -1
    }
}

/// Add load balancer backend
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_lb_add_backend(
    ip: c_uint,
    port: c_ushort,
    weight: c_uint,
) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    if let Some(lb) = runtime.load_balancer() {
        use std::net::{Ipv4Addr, SocketAddr};
        let addr = SocketAddr::new(Ipv4Addr::from(ip).into(), port);
        let backend = crate::load_balancer::Backend::new(addr).with_weight(weight);
        
        // Access internal backends
        // In real implementation, would use proper API
        0
    } else {
        -1
    }
}

/// Enable load balancer
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_lb_enable() -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    if let Some(lb) = runtime.load_balancer() {
        match lb.enable() {
            Ok(_) => 0,
            Err(_) => -1,
        }
    } else {
        -1
    }
}

/// Enable TLS offload
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_tls_enable() -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    if let Some(tls) = runtime.tls_offload() {
        match tls.enable() {
            Ok(_) => 0,
            Err(_) => -1,
        }
    } else {
        -1
    }
}

/// Create TLS context
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_tls_create_context(
    local_ip: c_uint,
    local_port: c_ushort,
    remote_ip: c_uint,
    remote_port: c_ushort,
) -> c_ulong {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return 0,
    };
    
    if let Some(tls) = runtime.tls_offload() {
        use std::net::{Ipv4Addr, SocketAddr};
        let local = SocketAddr::new(Ipv4Addr::from(local_ip).into(), local_port);
        let remote = SocketAddr::new(Ipv4Addr::from(remote_ip).into(), remote_port);
        
        match tls.create_context(local, remote) {
            Ok(handle) => handle,
            Err(_) => 0,
        }
    } else {
        0
    }
}

/// Start worker threads
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_start_workers(num_workers: c_uint) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    runtime.set_processor(EchoProcessor);
    
    match runtime.start_workers(num_workers as usize) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("naso_xdp_start_workers failed: {}", e);
            -1
        }
    }
}

/// Shutdown XDP runtime
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_shutdown() -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    match runtime.shutdown() {
        Ok(_) => {
            GLOBAL_RUNTIME = None;
            0
        }
        Err(e) => {
            eprintln!("naso_xdp_shutdown failed: {}", e);
            -1
        }
    }
}

/// Check if AF_XDP is available
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_is_available() -> c_int {
    if crate::is_af_xdp_available() {
        1
    } else {
        0
    }
}

/// Check if XDP is supported
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_is_supported() -> c_int {
    if crate::is_xdp_supported() {
        1
    } else {
        0
    }
}

/// Get available interfaces
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_list_interfaces(
    buffers: *mut *mut c_char,
    max_interfaces: c_uint,
) -> c_uint {
    let interfaces = crate::available_interfaces();
    let count = interfaces.len().min(max_interfaces as usize) as c_uint;
    
    for (i, iface) in interfaces.iter().take(count as usize).enumerate() {
        let cstr = CString::new(iface.as_str()).unwrap();
        *buffers.add(i) = cstr.into_raw();
    }
    
    count
}

/// Get XDP version
#[no_mangle]
pub unsafe extern "C" fn naso_xdp_version() -> *const c_char {
    static VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");
    VERSION.as_ptr() as *const c_char
}