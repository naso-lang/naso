//! FFI bindings for Naso DPDK integration
//!
//! Provides C-compatible functions for Naso compiler to call DPDK operations.

use crate::config::{DpdkConfig, PortConfig, MempoolConfig, EalConfig};
use crate::ethdev::{Ethdev, PortId};
use crate::mempool::Mempool;
use crate::packet::Packet;
use crate::error::{DpdkError, Result};
use crate::async_integration::{DpdkRuntime, EchoProcessor};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_uint, c_ulong, c_ushort, c_void};
use std::ptr;
use std::sync::Arc;

static mut GLOBAL_RUNTIME: Option<Arc<DpdkRuntime>> = None;

/// Initialize DPDK runtime with default configuration
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_init() -> c_int {
    match DpdkRuntime::new(DpdkConfig::default()) {
        Ok(rt) => {
            GLOBAL_RUNTIME = Some(Arc::new(rt));
            0
        }
        Err(e) => {
            eprintln!("naso_dpdk_init failed: {}", e);
            -1
        }
    }
}

/// Initialize DPDK runtime with custom configuration
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_init_config(
    coremask: c_ulong,
    memory_channels: c_uint,
    hugepage_dir: *const c_char,
) -> c_int {
    let mut config = DpdkConfig::default();
    
    if coremask != 0 {
        config.eal.coremask = Some(coremask);
    }
    
    if memory_channels > 0 {
        config.eal.memory_channels = Some(memory_channels);
    }
    
    if !hugepage_dir.is_null() {
        let dir = CStr::from_ptr(hugepage_dir).to_string_lossy().into_owned();
        config.eal.hugepages = Some(crate::config::HugepageConfig::Dir(dir.into()));
    }
    
    match DpdkRuntime::new(config) {
        Ok(rt) => {
            GLOBAL_RUNTIME = Some(Arc::new(rt));
            0
        }
        Err(e) => {
            eprintln!("naso_dpdk_init_config failed: {}", e);
            -1
        }
    }
}

/// Get the global DPDK runtime
fn get_runtime() -> Result<Arc<DpdkRuntime>> {
    unsafe {
        GLOBAL_RUNTIME.clone()
            .ok_or_else(|| DpdkError::EalNotInitialized)
    }
}

/// Setup a DPDK port
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_port_setup(
    port_id: c_uint,
    rx_queues: c_ushort,
    tx_queues: c_ushort,
    mtu: c_ushort,
    promiscuous: c_int,
) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    let mut config = PortConfig::default();
    config.rx_queues = rx_queues;
    config.tx_queues = tx_queues;
    config.mtu = mtu;
    config.promiscuous = promiscuous != 0;
    
    match runtime.setup_port(PortId(port_id as u16), config) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("naso_dpdk_port_setup failed: {}", e);
            -1
        }
    }
}

/// Start a DPDK port
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_port_start(port_id: c_uint) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    match runtime.start_port(PortId(port_id as u16)) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("naso_dpdk_port_start failed: {}", e);
            -1
        }
    }
}

/// Stop a DPDK port
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_port_stop(port_id: c_uint) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    match runtime.stop_port(PortId(port_id as u16)) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("naso_dpdk_port_stop failed: {}", e);
            -1
        }
    }
}

/// Receive burst of packets
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_rx_burst(
    port_id: c_uint,
    queue_id: c_ushort,
    packets: *mut *mut c_void,
    max_packets: c_ushort,
) -> c_ushort {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return 0,
    };
    
    let mut pkts: Vec<Packet> = Vec::with_capacity(max_packets as usize);
    pkts.resize(max_packets as usize, Packet::from_raw(ptr::null_mut()));
    
    match runtime.recv_packets(PortId(port_id as u16), queue_id, max_packets as usize) {
        Ok(received) => {
            let count = received.len() as c_ushort;
            for (i, pkt) in received.into_iter().enumerate() {
                if i < max_packets as usize {
                    *packets.add(i) = pkt.as_ptr() as *mut c_void;
                }
            }
            count
        }
        Err(_) => 0,
    }
}

/// Transmit burst of packets
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_tx_burst(
    port_id: c_uint,
    queue_id: c_ushort,
    packets: *const *mut c_void,
    num_packets: c_ushort,
) -> c_ushort {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return 0,
    };
    
    let mut sent = 0;
    for i in 0..num_packets as usize {
        let ptr = *packets.add(i);
        if ptr.is_null() {
            break;
        }
        
        let pkt = Packet::from_raw(ptr as *mut dpdk_sys::rte_mbuf);
        if let Err(_) = runtime.send_packet(PortId(port_id as u16), queue_id, pkt) {
            break;
        }
        sent += 1;
    }
    
    sent as c_ushort
}

/// Allocate a packet buffer
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_pkt_alloc() -> *mut c_void {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return ptr::null_mut(),
    };
    
    match runtime.mempool().alloc() {
        Ok(pkt) => pkt.as_ptr() as *mut c_void,
        Err(_) => ptr::null_mut(),
    }
}

/// Free a packet buffer
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_pkt_free(pkt: *mut c_void) {
    if pkt.is_null() {
        return;
    }
    
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return,
    };
    
    let pkt = Packet::from_raw(pkt as *mut dpdk_sys::rte_mbuf);
    runtime.mempool().free(pkt);
}

/// Get packet data pointer
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_pkt_data(pkt: *mut c_void) -> *mut c_void {
    if pkt.is_null() {
        return ptr::null_mut();
    }
    
    let pkt = Packet::from_raw(pkt as *mut dpdk_sys::rte_mbuf);
    pkt.data_ptr() as *mut c_void
}

/// Get packet length
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_pkt_len(pkt: *mut c_void) -> c_uint {
    if pkt.is_null() {
        return 0;
    }
    
    let pkt = Packet::from_raw(pkt as *mut dpdk_sys::rte_mbuf);
    pkt.len() as c_uint
}

/// Set packet length
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_pkt_set_len(pkt: *mut c_void, len: c_uint) -> c_int {
    if pkt.is_null() {
        return -1;
    }
    
    let mut pkt = Packet::from_raw(pkt as *mut dpdk_sys::rte_mbuf);
    match pkt.trim(len as usize) {
        Ok(_) => 0,
        Err(_) => -1,
    }
}

/// Get packet headroom
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_pkt_headroom(pkt: *mut c_void) -> c_uint {
    if pkt.is_null() {
        return 0;
    }
    
    let pkt = Packet::from_raw(pkt as *mut dpdk_sys::rte_mbuf);
    pkt.headroom() as c_uint
}

/// Get packet tailroom
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_pkt_tailroom(pkt: *mut c_void) -> c_uint {
    if pkt.is_null() {
        return 0;
    }
    
    let pkt = Packet::from_raw(pkt as *mut dpdk_sys::rte_mbuf);
    pkt.tailroom() as c_uint
}

/// Prepend to packet
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_pkt_prepend(pkt: *mut c_void, len: c_uint) -> *mut c_void {
    if pkt.is_null() {
        return ptr::null_mut();
    }
    
    let mut pkt = Packet::from_raw(pkt as *mut dpdk_sys::rte_mbuf);
    match pkt.prepend(len as usize) {
        Ok(ptr) => ptr as *mut c_void,
        Err(_) => ptr::null_mut(),
    }
}

/// Append to packet
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_pkt_append(pkt: *mut c_void, len: c_uint) -> *mut c_void {
    if pkt.is_null() {
        return ptr::null_mut();
    }
    
    let mut pkt = Packet::from_raw(pkt as *mut dpdk_sys::rte_mbuf);
    match pkt.append(len as usize) {
        Ok(ptr) => ptr as *mut c_void,
        Err(_) => ptr::null_mut(),
    }
}

/// Get number of available ports
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_port_count() -> c_uint {
    crate::ethdev::Ethdev::count_available() as c_uint
}

/// Check if port is available
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_port_available(port_id: c_uint) -> c_int {
    if crate::ethdev::Ethdev::is_port_available(PortId(port_id as u16)) {
        1
    } else {
        0
    }
}

/// Get port link status
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_port_link_status(
    port_id: c_uint,
    link_up: *mut c_int,
    link_speed: *mut c_uint,
    link_duplex: *mut c_ushort,
) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    match runtime.ethdev().link_status(PortId(port_id as u16)) {
        Ok(status) => {
            if !link_up.is_null() {
                *link_up = if status.link_up { 1 } else { 0 };
            }
            if !link_speed.is_null() {
                *link_speed = status.link_speed;
            }
            if !link_duplex.is_null() {
                *link_duplex = status.link_duplex;
            }
            0
        }
        Err(_) => -1,
    }
}

/// Get port statistics
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_port_stats(
    port_id: c_uint,
    ipackets: *mut c_ulong,
    opackets: *mut c_ulong,
    ibytes: *mut c_ulong,
    obytes: *mut c_ulong,
    ierrors: *mut c_ulong,
    oerrors: *mut c_ulong,
    imissed: *mut c_ulong,
    rx_nombuf: *mut c_ulong,
) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    match runtime.ethdev().port_stats(PortId(port_id as u16)) {
        Ok(stats) => {
            if !ipackets.is_null() { *ipackets = stats.ipackets; }
            if !opackets.is_null() { *opackets = stats.opackets; }
            if !ibytes.is_null() { *ibytes = stats.ibytes; }
            if !obytes.is_null() { *obytes = stats.obytes; }
            if !ierrors.is_null() { *ierrors = stats.ierrors; }
            if !oerrors.is_null() { *oerrors = stats.oerrors; }
            if !imissed.is_null() { *imissed = stats.imissed; }
            if !rx_nombuf.is_null() { *rx_nombuf = stats.rx_nombuf; }
            0
        }
        Err(_) => -1,
    }
}

/// Start worker threads
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_start_workers(num_workers: c_uint) -> c_int {
    let runtime = match get_runtime() {
        Ok(rt) => rt,
        Err(_) => return -1,
    };
    
    // Set default echo processor
    runtime.set_processor(EchoProcessor);
    
    match runtime.start_workers(num_workers as usize) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("naso_dpdk_start_workers failed: {}", e);
            -1
        }
    }
}

/// Shutdown DPDK runtime
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_shutdown() -> c_int {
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
            eprintln!("naso_dpdk_shutdown failed: {}", e);
            -1
        }
    }
}

/// Check if DPDK is available
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_is_available() -> c_int {
    if crate::is_dpdk_available() {
        1
    } else {
        0
    }
}

/// Get DPDK version
#[no_mangle]
pub unsafe extern "C" fn naso_dpdk_version() -> *const c_char {
    static VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");
    VERSION.as_ptr() as *const c_char
}

#[cfg(feature = "dpdk")]
extern crate dpdk_sys;