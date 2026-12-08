//! UMEM (Userspace Memory) management for AF_XDP
//!
//! Provides memory-mapped packet buffers shared between kernel and userspace
//! for zero-copy packet processing.

use crate::config::{UmemConfig, DEFAULT_FRAME_SIZE, DEFAULT_FRAME_COUNT};
use crate::error::{XdpError, Result};
use parking_lot::Mutex;
use std::alloc::{Layout, alloc, dealloc};
use std::ffi::c_void;
use std::os::unix::io::{AsRawFd, RawFd};
use std::ptr;
use std::sync::Arc;

#[cfg(feature = "af-xdp")]
use libc::{mmap, munmap, MAP_SHARED, PROT_READ, PROT_WRITE, MAP_HUGETLB, MAP_POPULATE, MAP_ANONYMOUS};

/// UMEM area representing a contiguous memory region
#[derive(Debug, Clone)]
pub struct UmemArea {
    /// Base pointer
    pub base: *mut c_void,
    /// Size in bytes
    pub size: usize,
    /// Frame size
    pub frame_size: u32,
    /// Frame count
    pub frame_count: u32,
    /// Headroom per frame
    pub headroom: u32,
    /// File descriptor (for mmap)
    pub fd: Option<RawFd>,
}

unsafe impl Send for UmemArea {}
unsafe impl Sync for UmemArea {}

impl UmemArea {
    /// Create a new UMEM area
    pub fn new(config: &UmemConfig) -> Result<Self> {
        let size = config.frame_size as usize * config.frame_count as usize;
        
        let (base, fd) = if config.use_hugepages {
            Self::allocate_hugepages(config, size)?
        } else {
            Self::allocate_regular(size)?
        };
        
        Ok(UmemArea {
            base,
            size,
            frame_size: config.frame_size,
            frame_count: config.frame_count,
            headroom: config.headroom,
            fd,
        })
    }
    
    /// Allocate regular memory
    fn allocate_regular(size: usize) -> Result<(*mut c_void, Option<RawFd>)> {
        let layout = Layout::from_size_align(size, 4096)
            .map_err(|e| XdpError::UmemCreationFailed(format!("Layout error: {}", e)))?;
        
        let ptr = unsafe { alloc(layout) };
        if ptr.is_null() {
            return Err(XdpError::UmemCreationFailed("Allocation failed".into()));
        }
        
        Ok((ptr as *mut c_void, None))
    }
    
    /// Allocate hugepages
    #[cfg(feature = "af-xdp")]
    fn allocate_hugepages(config: &UmemConfig, size: usize) -> Result<(*mut c_void, Option<RawFd>)> {
        use std::fs::File;
        use std::os::unix::io::AsRawFd;
        
        let path = config.hugepage_path
            .clone()
            .unwrap_or_else(|| "/mnt/huge".into());
        
        let file_path = format!("{}/naso-xdp-umem-{}", path.display(), std::process::id());
        let file = File::create(&file_path)
            .map_err(|e| XdpError::UmemCreationFailed(format!("Failed to create hugepage file: {}", e)))?;
        
        let fd = file.as_raw_fd();
        
        // Set file size
        unsafe {
            libc::ftruncate(fd, size as libc::off_t);
        }
        
        let ptr = unsafe {
            mmap(
                ptr::null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_SHARED | MAP_HUGETLB | MAP_POPULATE,
                fd,
                0,
            )
        };
        
        if ptr == libc::MAP_FAILED {
            return Err(XdpError::UmemCreationFailed("Hugepage mmap failed".into()));
        }
        
        Ok((ptr as *mut c_void, Some(fd)))
    }
    
    #[cfg(not(feature = "af-xdp"))]
    fn allocate_hugepages(_config: &UmemConfig, _size: usize) -> Result<(*mut c_void, Option<RawFd>)> {
        Err(XdpError::AfXdpNotAvailable("af-xdp feature required".into()))
    }
    
    /// Get frame pointer by index
    pub fn frame(&self, index: u32) -> *mut c_void {
        if index >= self.frame_count {
            return ptr::null_mut();
        }
        unsafe { self.base.add(index as usize * self.frame_size as usize) }
    }
    
    /// Get frame headroom pointer
    pub fn frame_headroom(&self, index: u32) -> *mut c_void {
        let frame = self.frame(index);
        if frame.is_null() {
            return ptr::null_mut();
        }
        frame
    }
    
    /// Get frame data pointer (after headroom)
    pub fn frame_data(&self, index: u32) -> *mut c_void {
        let frame = self.frame(index);
        if frame.is_null() {
            return ptr::null_mut();
        }
        unsafe { frame.add(self.headroom as usize) }
    }
    
    /// Get index from pointer
    pub fn index_of(&self, ptr: *mut c_void) -> Option<u32> {
        let base = self.base as usize;
        let ptr_addr = ptr as usize;
        
        if ptr_addr < base || ptr_addr >= base + self.size {
            return None;
        }
        
        let offset = ptr_addr - base;
        let index = offset / self.frame_size as usize;
        Some(index as u32)
    }
}

impl Drop for UmemArea {
    fn drop(&mut self) {
        if let Some(fd) = self.fd {
            unsafe {
                if libc::munmap(self.base, self.size) != 0 {
                    eprintln!("Warning: munmap failed");
                }
                libc::close(fd);
            }
        } else {
            let layout = Layout::from_size_align(self.size, 4096).unwrap();
            unsafe { dealloc(self.base as *mut u8, layout) };
        }
    }
}

/// UMEM manager for AF_XDP
pub struct Umem {
    area: UmemArea,
    config: UmemConfig,
    /// Fill ring (userspace -> kernel)
    fill_ring: Mutex<FillRing>,
    /// Completion ring (kernel -> userspace)
    comp_ring: Mutex<CompRing>,
    /// Frame allocation bitmap
    allocated: Mutex<Vec<bool>>,
    /// Free frame list (for fast allocation)
    free_frames: Mutex<Vec<u32>>,
}

/// Fill ring descriptor
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FillDesc {
    pub addr: u64,
}

impl FillDesc {
    pub fn new(addr: u64) -> Self {
        Self { addr }
    }
}

/// Completion ring descriptor
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CompDesc {
    pub addr: u64,
}

impl CompDesc {
    pub fn new(addr: u64) -> Self {
        Self { addr }
    }
}

/// Fill ring (producer: userspace, consumer: kernel)
struct FillRing {
    #[cfg(feature = "af-xdp")]
    ring: Option<ayaka::FillRing>,
    size: u32,
    mask: u32,
    producer: u32,
    consumer: u32,
    descriptors: Vec<FillDesc>,
}

impl FillRing {
    fn new(size: u32) -> Self {
        let ring_size = size.next_power_of_two();
        Self {
            #[cfg(feature = "af-xdp")]
            ring: None,
            size: ring_size,
            mask: ring_size - 1,
            producer: 0,
            consumer: 0,
            descriptors: vec![FillDesc::new(0); ring_size as usize],
        }
    }
    
    fn enqueue(&mut self, descs: &[FillDesc]) -> Result<u32> {
        let available = self.size - (self.producer - self.consumer);
        let count = descs.len().min(available as usize);
        
        if count == 0 {
            return Err(XdpError::RingFull("Fill ring full".into()));
        }
        
        for (i, desc) in descs.iter().take(count).enumerate() {
            let idx = (self.producer + i as u32) & self.mask;
            self.descriptors[idx as usize] = *desc;
        }
        
        self.producer += count as u32;
        Ok(count as u32)
    }
    
    fn needs_wakeup(&self) -> bool {
        self.consumer == self.producer
    }
}

/// Completion ring (producer: kernel, consumer: userspace)
struct CompRing {
    #[cfg(feature = "af-xdp")]
    ring: Option<ayaka::CompRing>,
    size: u32,
    mask: u32,
    producer: u32,
    consumer: u32,
    descriptors: Vec<CompDesc>,
}

impl CompRing {
    fn new(size: u32) -> Self {
        let ring_size = size.next_power_of_two();
        Self {
            #[cfg(feature = "af-xdp")]
            ring: None,
            size: ring_size,
            mask: ring_size - 1,
            producer: 0,
            consumer: 0,
            descriptors: vec![CompDesc::new(0); ring_size as usize],
        }
    }
    
    fn dequeue(&mut self, descs: &mut [CompDesc]) -> Result<u32> {
        let available = self.producer - self.consumer;
        let count = descs.len().min(available as usize);
        
        if count == 0 {
            return Err(XdpError::RingEmpty("Completion ring empty".into()));
        }
        
        for i in 0..count {
            let idx = (self.consumer + i as u32) & self.mask;
            descs[i] = self.descriptors[idx as usize];
        }
        
        self.consumer += count as u32;
        Ok(count as u32)
    }
}

impl Umem {
    /// Create a new UMEM
    pub fn new(config: UmemConfig) -> Result<Self> {
        let area = UmemArea::new(&config)?;
        let frame_count = config.frame_count;
        
        let fill_ring = FillRing::new(config.frame_count);
        let comp_ring = CompRing::new(config.frame_count);
        
        let allocated = vec![false; frame_count as usize];
        let free_frames: Vec<u32> = (0..frame_count).collect();
        
        Ok(Umem {
            area,
            config,
            fill_ring: Mutex::new(fill_ring),
            comp_ring: Mutex::new(comp_ring),
            allocated: Mutex::new(allocated),
            free_frames: Mutex::new(free_frames),
        })
    }
    
    /// Get UMEM area
    pub fn area(&self) -> &UmemArea {
        &self.area
    }
    
    /// Get configuration
    pub fn config(&self) -> &UmemConfig {
        &self.config
    }
    
    /// Get frame size
    pub fn frame_size(&self) -> u32 {
        self.config.frame_size
    }
    
    /// Get frame count
    pub fn frame_count(&self) -> u32 {
        self.config.frame_count
    }
    
    /// Allocate a frame
    pub fn alloc_frame(&self) -> Result<u32> {
        let mut free = self.free_frames.lock();
        if let Some(frame) = free.pop() {
            self.allocated.lock()[frame as usize] = true;
            Ok(frame)
        } else {
            Err(XdpError::UmemCreationFailed("No free frames".into()))
        }
    }
    
    /// Free a frame
    pub fn free_frame(&self, frame: u32) -> Result<()> {
        if frame >= self.config.frame_count {
            return Err(XdpError::InvalidConfig("Invalid frame index".into()));
        }
        
        self.allocated.lock()[frame as usize] = false;
        self.free_frames.lock().push(frame);
        Ok(())
    }
    
    /// Get frame pointer
    pub fn frame_ptr(&self, frame: u32) -> *mut c_void {
        self.area.frame(frame)
    }
    
    /// Get frame data pointer
    pub fn frame_data_ptr(&self, frame: u32) -> *mut c_void {
        self.area.frame_data(frame)
    }
    
    /// Enqueue frames to fill ring
    pub fn fill_frames(&self, frames: &[u32]) -> Result<u32> {
        let descs: Vec<FillDesc> = frames.iter()
            .map(|&f| FillDesc::new(self.area.frame(f) as u64))
            .collect();
        
        self.fill_ring.lock().enqueue(&descs)
    }
    
    /// Dequeue frames from completion ring
    pub fn complete_frames(&self, max_frames: usize) -> Result<Vec<u32>> {
        let mut descs = vec![CompDesc::new(0); max_frames];
        let count = self.comp_ring.lock().dequeue(&mut descs)?;
        
        let frames: Vec<u32> = descs[..count as usize]
            .iter()
            .filter_map(|d| self.area.index_of(d.addr as *mut c_void))
            .collect();
        
        Ok(frames)
    }
    
    /// Get fill ring producer index
    pub fn fill_producer(&self) -> u32 {
        self.fill_ring.lock().producer
    }
    
    /// Get fill ring consumer index
    pub fn fill_consumer(&self) -> u32 {
        self.fill_ring.lock().consumer
    }
    
    /// Get completion ring producer index
    pub fn comp_producer(&self) -> u32 {
        self.comp_ring.lock().producer
    }
    
    /// Get completion ring consumer index
    pub fn comp_consumer(&self) -> u32 {
        self.comp_ring.lock().consumer
    }
    
    /// Check if fill ring needs wakeup
    pub fn fill_needs_wakeup(&self) -> bool {
        self.fill_ring.lock().needs_wakeup()
    }
    
    /// Get UMEM file descriptor (for socket creation)
    #[cfg(feature = "af-xdp")]
    pub fn fd(&self) -> Option<RawFd> {
        self.area.fd
    }
    
    #[cfg(not(feature = "af-xdp"))]
    pub fn fd(&self) -> Option<RawFd> {
        None
    }
}

/// UMEM builder for convenient construction
pub struct UmemBuilder {
    config: UmemConfig,
}

impl UmemBuilder {
    /// Create a new builder
    pub fn new() -> Self {
        Self {
            config: UmemConfig::default(),
        }
    }
    
    /// Set frame size
    pub fn frame_size(mut self, size: u32) -> Self {
        self.config.frame_size = size;
        self
    }
    
    /// Set frame count
    pub fn frame_count(mut self, count: u32) -> Self {
        self.config.frame_count = count;
        self
    }
    
    /// Set headroom
    pub fn headroom(mut self, headroom: u32) -> Self {
        self.config.headroom = headroom;
        self
    }
    
    /// Use hugepages
    pub fn use_hugepages(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.config.use_hugepages = true;
        self.config.hugepage_path = Some(path.into());
        self
    }
    
    /// Build the UMEM
    pub fn build(self) -> Result<Umem> {
        Umem::new(self.config)
    }
}

impl Default for UmemBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_umem_config_default() {
        let config = UmemConfig::default();
        assert_eq!(config.frame_size, DEFAULT_FRAME_SIZE);
        assert_eq!(config.frame_count, DEFAULT_FRAME_COUNT);
        assert_eq!(config.headroom, 256);
    }
    
    #[test]
    fn test_umem_builder() {
        let builder = UmemBuilder::new()
            .frame_size(4096)
            .frame_count(8192)
            .headroom(512);
        assert_eq!(builder.config.frame_size, 4096);
        assert_eq!(builder.config.frame_count, 8192);
        assert_eq!(builder.config.headroom, 512);
    }
    
    #[test]
    fn test_fill_desc() {
        let desc = FillDesc::new(0x1000);
        assert_eq!(desc.addr, 0x1000);
    }
}