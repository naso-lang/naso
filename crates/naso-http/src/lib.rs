//! Naso HTTP - Connection Lifecycle Optimization (Phase 37)
//! Production-grade HTTP/1.1 + HTTP/2 + HTTP/3 with zero-allocation fast path

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "std")]
extern crate std;

#[macro_use]
extern crate alloc;

// Core modules
pub mod http1;
pub mod http2;
#[cfg(feature = "http3")]
pub mod http3;
pub mod pool;
pub mod tls_session;
pub mod compression;
pub mod client;
pub mod server;
pub mod connection;
pub mod error;

// Re-exports
pub use error::{HttpError, Result};
pub use connection::{Connection, ConnectionState, ConnectionConfig};
pub use pool::{ConnectionPool, PoolConfig, PooledConnection};
pub use client::{HttpClient, ClientBuilder, Request, Response};
pub use server::{HttpServer, ServerConfig, RequestHandler};
pub use http1::{Http1Connection, Http1Codec, KeepAliveConfig};
#[cfg(feature = "http2")]
pub use http2::{Http2Connection, Http2Codec, StreamId, Settings};
#[cfg(feature = "http3")]
pub use http3::{Http3Connection, Http3Codec, QuicConfig};
pub use tls_session::{TlsSessionCache, TlsSession, SessionTicket};
pub use compression::{CompressionCodec, CompressionAlgorithm, CompressionConfig};

// Re-export common types
pub use http::{HeaderMap as HttpHeaderMap, Method as HttpMethod, StatusCode, Version};
pub use std::net::SocketAddr;
pub use bytes::Bytes;
pub use smallvec::SmallVec;

/// Maximum number of headers in a request/response
pub const MAX_HEADERS: usize = 64;

/// Maximum header name length
pub const MAX_HEADER_NAME_LEN: usize = 256;

/// Maximum header value length
pub const MAX_HEADER_VALUE_LEN: usize = 8192;

/// Default keep-alive timeout in milliseconds
pub const DEFAULT_KEEP_ALIVE_TIMEOUT_MS: u64 = 75_000;

/// Default max requests per connection (HTTP/1.1 pipelining)
pub const DEFAULT_MAX_REQUESTS_PER_CONNECTION: u32 = 100;

/// HTTP version negotiation result
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpVersion {
    Http10,
    Http11,
    Http2,
    Http3,
}

impl HttpVersion {
    pub fn from_alpn(alpn: &[u8]) -> Option<Self> {
        if alpn == b"h2" {
            Some(HttpVersion::Http2)
        } else if alpn == b"h3" || alpn == b"h3-29" || alpn == b"h3-27" {
            Some(HttpVersion::Http3)
        } else if alpn == b"http/1.1" || alpn == b"http/1.0" {
            Some(HttpVersion::Http11)
        } else {
            None
        }
    }

    pub fn alpn_protocol(&self) -> &'static [u8] {
        match self {
            HttpVersion::Http3 => b"h3",
            HttpVersion::Http2 => b"h2",
            HttpVersion::Http11 => b"http/1.1",
            HttpVersion::Http10 => b"http/1.0",
        }
    }
}

impl std::hash::Hash for HttpVersion {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
    }
}

/// Connection lifecycle events for observability
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionEvent {
    /// New connection established
    Connected,
    /// TLS handshake completed
    TlsHandshakeComplete,
    /// HTTP/1.1 request received
    RequestReceived,
    /// HTTP/2 stream opened
    StreamOpened,
    /// HTTP/3 stream opened
    QuicStreamOpened,
    /// Response sent
    ResponseSent,
    /// Keep-alive timeout
    KeepAliveTimeout,
    /// Connection closed gracefully
    Closed,
    /// Connection closed with error
    Error,
}

/// Zero-copy buffer for request/response bodies
#[derive(Debug, Clone)]
pub struct ZeroCopyBuffer {
    data: Bytes,
    offset: usize,
    len: usize,
}

impl ZeroCopyBuffer {
    pub fn new(data: Bytes) -> Self {
        let len = data.len();
        ZeroCopyBuffer { data, offset: 0, len }
    }

    pub fn empty() -> Self {
        ZeroCopyBuffer { data: Bytes::new(), offset: 0, len: 0 }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data[self.offset..self.offset + self.len]
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn advance(&mut self, n: usize) {
        self.offset = (self.offset + n).min(self.offset + self.len);
        self.len = self.len.saturating_sub(n);
    }

    pub fn split_at(&mut self, at: usize) -> ZeroCopyBuffer {
        let at = at.min(self.len);
        let split = ZeroCopyBuffer {
            data: self.data.slice(self.offset..self.offset + at),
            offset: 0,
            len: at,
        };
        self.advance(at);
        split
    }

    /// Get mutable reference to the underlying Bytes
    pub fn as_bytes_mut(&mut self) -> &mut Bytes {
        &mut self.data
    }
}

/// Header storage optimized for small header sets
#[derive(Debug, Default, Clone)]
pub struct HeaderMap {
    headers: SmallVec<[HeaderEntry; 16]>,
}

#[derive(Debug, Clone)]
struct HeaderEntry {
    name: Bytes,
    value: Bytes,
}

impl HeaderMap {
    pub fn new() -> Self {
        HeaderMap { headers: SmallVec::new() }
    }

    pub fn with_capacity(cap: usize) -> Self {
        HeaderMap { headers: SmallVec::with_capacity(cap) }
    }

    pub fn insert(&mut self, name: Bytes, value: Bytes) {
        // Remove existing header with same name (case-insensitive)
        self.headers.retain(|h| !h.name.eq_ignore_ascii_case(&name));
        self.headers.push(HeaderEntry { name, value });
    }

    pub fn get(&self, name: &[u8]) -> Option<&[u8]> {
        self.headers.iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_ref())
    }

    pub fn remove(&mut self, name: &[u8]) -> Option<Bytes> {
        if let Some(pos) = self.headers.iter().position(|h| h.name.eq_ignore_ascii_case(name)) {
            Some(self.headers.remove(pos).value)
        } else {
            None
        }
    }

    pub fn len(&self) -> usize {
        self.headers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.headers.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.headers.iter().map(|h| (h.name.as_ref(), h.value.as_ref()))
    }

    pub fn drain(&mut self) -> impl Iterator<Item = (Bytes, Bytes)> + '_ {
        self.headers.drain(..).map(|h| (h.name, h.value))
    }
}

/// Connection reuse statistics
#[derive(Debug, Default, Clone, Copy)]
pub struct ConnectionStats {
    pub requests_sent: u64,
    pub responses_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub keep_alive_hits: u64,
    pub keep_alive_misses: u64,
    pub tls_resumptions: u64,
    pub compression_ratio: f32,
}

impl ConnectionStats {
    pub fn connection_reuse_rate(&self) -> f32 {
        let total = self.keep_alive_hits + self.keep_alive_misses;
        if total == 0 { 0.0 } else { self.keep_alive_hits as f32 / total as f32 }
    }
}

/// Fast path configuration for zero-allocation hot paths
#[derive(Debug, Clone)]
pub struct FastPathConfig {
    /// Enable zero-copy receive
    pub zero_copy_recv: bool,
    /// Enable zero-copy send (sendfile/splice)
    pub zero_copy_send: bool,
    /// Pre-allocate buffers for common request sizes
    pub preallocate_buffers: bool,
    /// Buffer size for pre-allocation
    pub buffer_size: usize,
    /// Enable SIMD-accelerated parsing (Phase 36)
    pub simd_parsing: bool,
    /// Enable SIMD-accelerated compression
    pub simd_compression: bool,
}

impl Default for FastPathConfig {
    fn default() -> Self {
        FastPathConfig {
            zero_copy_recv: true,
            zero_copy_send: true,
            preallocate_buffers: true,
            buffer_size: 16384,
            simd_parsing: true,
            simd_compression: true,
        }
    }
}

/// Initialize the HTTP subsystem (called once at startup)
pub fn init() {
    #[cfg(feature = "tls")]
    rustls::crypto::ring::default_provider().install_default().ok();
    
    tracing::info!("Naso HTTP subsystem initialized (Phase 37)");
}

/// Shutdown the HTTP subsystem
pub fn shutdown() {
    tracing::info!("Naso HTTP subsystem shutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_header_map() {
        let mut headers = HeaderMap::new();
        headers.insert(Bytes::from_static(b"Content-Type"), Bytes::from_static(b"application/json"));
        headers.insert(Bytes::from_static(b"Host"), Bytes::from_static(b"example.com"));
        
        assert_eq!(headers.get(b"content-type"), Some(&b"application/json"[..]));
        assert_eq!(headers.get(b"host"), Some(&b"example.com"[..]));
        assert_eq!(headers.len(), 2);
        
        headers.insert(Bytes::from_static(b"Content-Type"), Bytes::from_static(b"text/plain"));
        assert_eq!(headers.get(b"content-type"), Some(&b"text/plain"[..]));
        assert_eq!(headers.len(), 2);
    }

    #[test]
    fn test_zero_copy_buffer() {
        let data = Bytes::from_static(b"Hello, World!");
        let mut buf = ZeroCopyBuffer::new(data);
        
        assert_eq!(buf.len(), 13);
        assert_eq!(buf.as_bytes(), b"Hello, World!");
        
        buf.advance(7);
        assert_eq!(buf.len(), 6);
        assert_eq!(buf.as_bytes(), b"World!");
        
        let split = buf.split_at(3);
        assert_eq!(split.as_bytes(), b"Wor");
        assert_eq!(buf.as_bytes(), b"ld!");
    }

    #[test]
    fn test_http_version_alpn() {
        assert_eq!(HttpVersion::from_alpn(b"h2"), Some(HttpVersion::Http2));
        assert_eq!(HttpVersion::from_alpn(b"h3"), Some(HttpVersion::Http3));
        assert_eq!(HttpVersion::from_alpn(b"http/1.1"), Some(HttpVersion::Http11));
        assert_eq!(HttpVersion::from_alpn(b"unknown"), None);
    }
}