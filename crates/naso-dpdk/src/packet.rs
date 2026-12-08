//! Packet (mbuf) manipulation for DPDK

use crate::error::{DpdkError, Result};
use std::ptr;

#[cfg(feature = "dpdk")]
use dpdk_sys;

/// DPDK packet (mbuf) wrapper
pub struct Packet {
    #[cfg(feature = "dpdk")]
    ptr: *mut dpdk_sys::rte_mbuf,
    
    // For non-dpdk feature, we still need a ptr field for the type to compile
    #[cfg(not(feature = "dpdk"))]
    ptr: *mut std::ffi::c_void,
}

impl Packet {
    /// Create a packet from raw mbuf pointer
    #[cfg(feature = "dpdk")]
    pub fn from_raw(ptr: *mut dpdk_sys::rte_mbuf) -> Self {
        Self { ptr }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn from_raw(_ptr: *mut std::ffi::c_void) -> Self {
        Self { ptr: std::ptr::null_mut() }
    }
    
    /// Get raw mbuf pointer
    #[cfg(feature = "dpdk")]
    pub fn as_ptr(&self) -> *mut dpdk_sys::rte_mbuf {
        self.ptr
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn as_ptr(&self) -> *mut std::ffi::c_void {
        self.ptr
    }
    
    /// Get packet data pointer
    #[cfg(feature = "dpdk")]
    pub fn data_ptr(&self) -> *mut u8 {
        unsafe { 
            // rte_pktmbuf_mtod is a macro, use direct pointer arithmetic
            (self.ptr as *mut u8).add((*self.ptr).data_off as usize)
        }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn data_ptr(&self) -> *mut u8 {
        std::ptr::null_mut()
    }
    
    /// Get packet data as slice
    #[cfg(feature = "dpdk")]
    pub fn data(&self) -> &[u8] {
        let len = self.len();
        if len == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(self.data_ptr(), len) }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn data(&self) -> &[u8] {
        &[]
    }
    
    /// Get mutable packet data as slice
    #[cfg(feature = "dpdk")]
    pub fn data_mut(&mut self) -> &mut [u8] {
        let len = self.len();
        if len == 0 {
            return &mut [];
        }
        unsafe { std::slice::from_raw_parts_mut(self.data_ptr(), len) }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut []
    }
    
    /// Get packet length
    #[cfg(feature = "dpdk")]
    pub fn len(&self) -> usize {
        unsafe { (*self.ptr).pkt_len as usize }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn len(&self) -> usize {
        0
    }
    
    /// Check if packet is empty
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    
    /// Get data length (single segment)
    #[cfg(feature = "dpdk")]
    pub fn data_len(&self) -> usize {
        unsafe { (*self.ptr).data_len as usize }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn data_len(&self) -> usize {
        0
    }
    
    /// Get number of segments
    #[cfg(feature = "dpdk")]
    pub fn nb_segs(&self) -> u16 {
        unsafe { (*self.ptr).nb_segs }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn nb_segs(&self) -> u16 {
        0
    }
    
    /// Get packet headroom (bytes before data)
    #[cfg(feature = "dpdk")]
    pub fn headroom(&self) -> usize {
        unsafe { (*self.ptr).data_off as usize }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn headroom(&self) -> usize {
        0
    }
    
    /// Get packet tailroom (bytes after data)
    #[cfg(feature = "dpdk")]
    pub fn tailroom(&self) -> usize {
        let buf_len = unsafe { (*self.ptr).buf_len as usize };
        let data_off = unsafe { (*self.ptr).data_off as usize };
        let data_len = self.data_len();
        buf_len.saturating_sub(data_off + data_len)
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn tailroom(&self) -> usize {
        0
    }
    
    /// Get VLAN TCI
    #[cfg(feature = "dpdk")]
    pub fn vlan_tci(&self) -> u16 {
        unsafe { (*self.ptr).vlan_tci }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn vlan_tci(&self) -> u16 {
        0
    }
    
    /// Get RSS hash
    #[cfg(feature = "dpdk")]
    pub fn rss_hash(&self) -> u32 {
        unsafe { (*self.ptr).hash.rss }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn rss_hash(&self) -> u32 {
        0
    }
    
    /// Get ol_flags (offload flags)
    #[cfg(feature = "dpdk")]
    pub fn ol_flags(&self) -> u64 {
        unsafe { (*self.ptr).ol_flags }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn ol_flags(&self) -> u64 {
        0
    }
    
    /// Prepend data to packet (adjust headroom)
    #[cfg(feature = "dpdk")]
    pub fn prepend(&mut self, len: usize) -> Result<*mut u8> {
        let ptr = unsafe { dpdk_sys::rte_pktmbuf_prepend(self.ptr, len as u16) };
        if ptr.is_null() {
            return Err(DpdkError::BufferTooSmall(len, self.headroom()));
        }
        Ok(ptr as *mut u8)
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn prepend(&mut self, _len: usize) -> Result<*mut u8> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Append data to packet (adjust tailroom)
    #[cfg(feature = "dpdk")]
    pub fn append(&mut self, len: usize) -> Result<*mut u8> {
        let ptr = unsafe { dpdk_sys::rte_pktmbuf_append(self.ptr, len as u16) };
        if ptr.is_null() {
            return Err(DpdkError::BufferTooSmall(len, self.tailroom()));
        }
        Ok(ptr as *mut u8)
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn append(&mut self, _len: usize) -> Result<*mut u8> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Adjust packet data pointer (move start of data)
    #[cfg(feature = "dpdk")]
    pub fn adjust(&mut self, len: isize) -> Result<()> {
        let ret = unsafe { dpdk_sys::rte_pktmbuf_adj(self.ptr, len as i16) };
        if ret.is_null() {
            return Err(DpdkError::InvalidPacket("adjust failed".into()));
        }
        Ok(())
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn adjust(&mut self, _len: isize) -> Result<()> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Trim packet to specified length
    #[cfg(feature = "dpdk")]
    pub fn trim(&mut self, len: usize) -> Result<()> {
        let ret = unsafe { dpdk_sys::rte_pktmbuf_trim(self.ptr, len as u16) };
        if ret != 0 {
            return Err(DpdkError::InvalidPacket("trim failed".into()));
        }
        Ok(())
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn trim(&mut self, _len: usize) -> Result<()> {
        Err(DpdkError::FeatureNotEnabled("dpdk feature required".into()))
    }
    
    /// Clone packet (reference counted)
    #[cfg(feature = "dpdk")]
    pub fn clone(&self) -> Self {
        let ptr = unsafe { dpdk_sys::rte_pktmbuf_clone(self.ptr, std::ptr::null_mut()) };
        Self::from_raw(ptr)
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn clone(&self) -> Self {
        Self { ptr: std::ptr::null_mut() }
    }
    
    /// Get reference count
    #[cfg(feature = "dpdk")]
    pub fn refcnt(&self) -> u16 {
        unsafe { (*self.ptr).refcnt }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn refcnt(&self) -> u16 {
        0
    }
    
    /// Get next segment
    #[cfg(feature = "dpdk")]
    pub fn next(&self) -> Option<Packet> {
        let next = unsafe { (*self.ptr).next };
        if next.is_null() {
            None
        } else {
            Some(Self::from_raw(next))
        }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn next(&self) -> Option<Packet> {
        None
    }
    
    /// Iterate over all segments
    #[cfg(feature = "dpdk")]
    pub fn segments(&self) -> Segments {
        Segments { current: Some(self.clone()) }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn segments(&self) -> Segments {
        Segments { current: None }
    }
    
    /// Get packet type (L2/L3/L4 classification)
    #[cfg(feature = "dpdk")]
    pub fn packet_type(&self) -> u32 {
        unsafe { (*self.ptr).packet_type }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn packet_type(&self) -> u32 {
        0
    }
    
    /// Get timestamp (if hardware timestamping enabled)
    #[cfg(feature = "dpdk")]
    pub fn timestamp(&self) -> Option<u64> {
        let flags = self.ol_flags();
        if flags & dpdk_sys::RTE_MBUF_F_RX_TIMESTAMP as u64 != 0 {
            Some(unsafe { (*self.ptr).timestamp })
        } else {
            None
        }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn timestamp(&self) -> Option<u64> {
        None
    }
    
    /// Set packet metadata for TX offload
    #[cfg(feature = "dpdk")]
    pub fn set_tx_offload(&mut self, l2_len: u16, l3_len: u16, l4_len: u16, tso_segsz: u16) {
        unsafe {
            (*self.ptr).l2_len = l2_len;
            (*self.ptr).l3_len = l3_len;
            (*self.ptr).l4_len = l4_len;
            (*self.ptr).tso_segsz = tso_segsz;
            (*self.ptr).ol_flags |= dpdk_sys::RTE_MBUF_F_TX_TCP_SEG as u64;
        }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn set_tx_offload(&mut self, _l2_len: u16, _l3_len: u16, _l4_len: u16, _tso_segsz: u16) {}
    
    /// Set checksum offload flags
    #[cfg(feature = "dpdk")]
    pub fn set_checksum_offload(&mut self, ipv4: bool, tcp: bool, udp: bool, sctp: bool) {
        unsafe {
            let mut flags = 0u64;
            if ipv4 {
                flags |= dpdk_sys::RTE_MBUF_F_TX_IP_CKSUM as u64;
            }
            if tcp {
                flags |= dpdk_sys::RTE_MBUF_F_TX_TCP_CKSUM as u64;
            }
            if udp {
                flags |= dpdk_sys::RTE_MBUF_F_TX_UDP_CKSUM as u64;
            }
            if sctp {
                flags |= dpdk_sys::RTE_MBUF_F_TX_SCTP_CKSUM as u64;
            }
            (*self.ptr).ol_flags |= flags;
        }
    }
    
    #[cfg(not(feature = "dpdk"))]
    pub fn set_checksum_offload(&mut self, _ipv4: bool, _tcp: bool, _udp: bool, _sctp: bool) {}
}

/// Iterator over packet segments
pub struct Segments {
    current: Option<Packet>,
}

impl Iterator for Segments {
    type Item = Packet;
    
    fn next(&mut self) -> Option<Self::Item> {
        let current = self.current.take()?;
        self.current = current.next();
        Some(current)
    }
}

/// Reference to a packet (non-owning)
pub struct PacketRef<'a> {
    packet: &'a Packet,
}

impl<'a> PacketRef<'a> {
    pub fn new(packet: &'a Packet) -> Self {
        Self { packet }
    }
    
    pub fn data(&self) -> &[u8] {
        self.packet.data()
    }
    
    pub fn len(&self) -> usize {
        self.packet.len()
    }
    
    pub fn headroom(&self) -> usize {
        self.packet.headroom()
    }
    
    pub fn tailroom(&self) -> usize {
        self.packet.tailroom()
    }
}

/// Mutable reference to a packet
pub struct PacketMut<'a> {
    packet: &'a mut Packet,
}

impl<'a> PacketMut<'a> {
    pub fn new(packet: &'a mut Packet) -> Self {
        Self { packet }
    }
    
    pub fn data(&self) -> &[u8] {
        self.packet.data()
    }
    
    pub fn data_mut(&mut self) -> &mut [u8] {
        self.packet.data_mut()
    }
    
    pub fn len(&self) -> usize {
        self.packet.len()
    }
    
    pub fn prepend(&mut self, len: usize) -> Result<*mut u8> {
        self.packet.prepend(len)
    }
    
    pub fn append(&mut self, len: usize) -> Result<*mut u8> {
        self.packet.append(len)
    }
    
    pub fn adjust(&mut self, len: isize) -> Result<()> {
        self.packet.adjust(len)
    }
    
    pub fn trim(&mut self, len: usize) -> Result<()> {
        self.packet.trim(len)
    }
}

/// Mbuf type alias for compatibility
pub type Mbuf = Packet;

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_packet_methods() {
        // These tests require DPDK feature, just verify method signatures compile
        let _ = Packet::len;
        let _ = Packet::data;
        let _ = Packet::data_mut;
        let _ = Packet::prepend;
        let _ = Packet::append;
    }
}