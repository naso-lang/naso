//! Connection lifecycle management

use crate::error::{HttpError, Result};
use crate::{ConnectionEvent, ConnectionStats, FastPathConfig, HttpVersion, ZeroCopyBuffer};
use bytes::Bytes;
use parking_lot::RwLock;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, trace};

/// Connection state machine
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    /// Connection being established
    Connecting,
    /// TLS handshake in progress
    TlsHandshaking,
    /// Connection ready for requests
    Ready,
    /// Request being processed
    Processing,
    /// Response being sent
    Sending,
    /// Idle, waiting for next request (keep-alive)
    Idle,
    /// Connection closing gracefully
    Closing,
    /// Connection closed
    Closed,
    /// Connection error state
    Error,
}

impl ConnectionState {
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            ConnectionState::Connecting
                | ConnectionState::TlsHandshaking
                | ConnectionState::Ready
                | ConnectionState::Processing
                | ConnectionState::Sending
                | ConnectionState::Idle
        )
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, ConnectionState::Closed | ConnectionState::Error)
    }
}

/// Connection configuration
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    /// Maximum requests per connection (HTTP/1.1 pipelining)
    pub max_requests: u32,
    /// Keep-alive timeout
    pub keep_alive_timeout: Duration,
    /// Request timeout
    pub request_timeout: Duration,
    /// Idle timeout (for connection pool)
    pub idle_timeout: Duration,
    /// Enable TCP_NODELAY
    pub nodelay: bool,
    /// TCP send buffer size
    pub send_buffer_size: usize,
    /// TCP receive buffer size
    pub recv_buffer_size: usize,
    /// Fast path configuration
    pub fast_path: FastPathConfig,
    /// HTTP version to negotiate
    pub http_version: HttpVersion,
    /// Enable TLS
    pub tls_enabled: bool,
    /// ALPN protocols for TLS
    pub alpn_protocols: Vec<Vec<u8>>,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        ConnectionConfig {
            max_requests: super::DEFAULT_MAX_REQUESTS_PER_CONNECTION,
            keep_alive_timeout: Duration::from_millis(super::DEFAULT_KEEP_ALIVE_TIMEOUT_MS),
            request_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(90),
            nodelay: true,
            send_buffer_size: 65536,
            recv_buffer_size: 65536,
            fast_path: FastPathConfig::default(),
            http_version: HttpVersion::Http11,
            tls_enabled: false,
            alpn_protocols: vec![b"h2".to_vec(), b"http/1.1".to_vec()],
        }
    }
}

/// Connection statistics
#[derive(Debug)]
pub struct ConnectionStatsInner {
    pub requests_sent: AtomicU64,
    pub responses_received: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub bytes_received: AtomicU64,
    pub keep_alive_hits: AtomicU64,
    pub keep_alive_misses: AtomicU64,
    pub tls_resumptions: AtomicU64,
    pub compression_ratio: AtomicU64, // Store as fixed-point (x1000)
    pub created_at: Instant,
    pub last_activity: AtomicU64, // Unix timestamp nanos
}

impl ConnectionStatsInner {
    pub fn new() -> Self {
        ConnectionStatsInner {
            requests_sent: AtomicU64::new(0),
            responses_received: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            keep_alive_hits: AtomicU64::new(0),
            keep_alive_misses: AtomicU64::new(0),
            tls_resumptions: AtomicU64::new(0),
            compression_ratio: AtomicU64::new(0),
            created_at: Instant::now(),
            last_activity: AtomicU64::new(0),
        }
    }

    pub fn record_activity(&self) {
        self.last_activity.store(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64,
            Ordering::Relaxed
        );
    }

    pub fn idle_duration(&self) -> Duration {
        let last = self.last_activity.load(Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        Duration::from_nanos(now.saturating_sub(last))
    }

    pub fn to_stats(&self) -> crate::ConnectionStats {
        crate::ConnectionStats {
            requests_sent: self.requests_sent.load(Ordering::Relaxed),
            responses_received: self.responses_received.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            keep_alive_hits: self.keep_alive_hits.load(Ordering::Relaxed),
            keep_alive_misses: self.keep_alive_misses.load(Ordering::Relaxed),
            tls_resumptions: self.tls_resumptions.load(Ordering::Relaxed),
            compression_ratio: self.compression_ratio.load(Ordering::Relaxed) as f32 / 1000.0,
        }
    }
}

/// A reusable HTTP connection with lifecycle management
pub struct Connection {
    /// Unique connection ID
    id: u64,
    /// Remote address
    remote_addr: SocketAddr,
    /// Current state
    state: RwLock<ConnectionState>,
    /// Configuration
    config: ConnectionConfig,
    /// Statistics
    stats: Arc<ConnectionStatsInner>,
    /// Request counter for this connection
    request_count: AtomicU64,
    /// Whether connection is being reused
    reused: AtomicBool,
    /// HTTP version negotiated
    http_version: RwLock<HttpVersion>,
    /// TLS session ID for resumption
    tls_session_id: RwLock<Option<Bytes>>,
    /// Event callback
    event_callback: Option<Arc<dyn Fn(ConnectionEvent) + Send + Sync>>,
}

impl Connection {
    /// Create a new connection
    pub fn new(
        id: u64,
        remote_addr: SocketAddr,
        config: ConnectionConfig,
    ) -> Self {
        let stats = Arc::new(ConnectionStatsInner::new());
        stats.record_activity();

        Connection {
            id,
            remote_addr,
            state: RwLock::new(ConnectionState::Connecting),
            config,
            stats,
            request_count: AtomicU64::new(0),
            reused: AtomicBool::new(false),
            http_version: RwLock::new(HttpVersion::Http11),
            tls_session_id: RwLock::new(None),
            event_callback: None,
        }
    }

    /// Set event callback
    pub fn set_event_callback<F>(&mut self, callback: F)
    where
        F: Fn(ConnectionEvent) + Send + Sync + 'static,
    {
        self.event_callback = Some(Arc::new(callback));
    }

    /// Emit an event
    fn emit_event(&self, event: ConnectionEvent) {
        if let Some(cb) = &self.event_callback {
            cb(event);
        }
        trace!(connection_id = self.id, ?event, "Connection event");
    }

    /// Get connection ID
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Get remote address
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    /// Get current state
    pub fn state(&self) -> ConnectionState {
        *self.state.read()
    }

    /// Set state
    pub fn set_state(&self, new_state: ConnectionState) {
        let old_state = *self.state.read();
        if old_state != new_state {
            debug!(connection_id = self.id, ?old_state, ?new_state, "State transition");
            *self.state.write() = new_state;
            
            match new_state {
                ConnectionState::Ready => self.emit_event(ConnectionEvent::Connected),
                ConnectionState::Processing => {
                    self.emit_event(ConnectionEvent::RequestReceived);
                }
                ConnectionState::Idle => {
                    self.emit_event(ConnectionEvent::KeepAliveTimeout);
                }
                ConnectionState::Closed => self.emit_event(ConnectionEvent::Closed),
                ConnectionState::Error => self.emit_event(ConnectionEvent::Error),
                _ => {}
            }
        }
    }

    /// Get configuration
    pub fn config(&self) -> &ConnectionConfig {
        &self.config
    }

    /// Get statistics
    pub fn stats(&self) -> crate::ConnectionStats {
        self.stats.to_stats()
    }

    /// Increment request count
    pub fn increment_request_count(&self) -> u64 {
        self.stats.requests_sent.fetch_add(1, Ordering::Relaxed);
        self.stats.record_activity();
        self.request_count.fetch_add(1, Ordering::Relaxed)
    }

    /// Get request count
    pub fn request_count(&self) -> u64 {
        self.request_count.load(Ordering::Relaxed)
    }

    /// Check if connection can accept more requests
    pub fn can_accept_request(&self) -> bool {
        let state = self.state();
        if !state.is_active() {
            return false;
        }
        if self.request_count() >= self.config.max_requests as u64 {
            return false;
        }
        true
    }

    /// Check if connection is healthy (active and not idle)
    pub async fn is_healthy(&self) -> bool {
        self.state().is_active() && !self.is_idle()
    }

    /// Mark connection as reused
    pub fn mark_reused(&self) {
        self.reused.store(true, Ordering::Relaxed);
        self.stats.keep_alive_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Mark connection as new (not reused)
    pub fn mark_new(&self) {
        self.reused.store(false, Ordering::Relaxed);
        self.stats.keep_alive_misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Check if connection was reused
    pub fn is_reused(&self) -> bool {
        self.reused.load(Ordering::Relaxed)
    }

    /// Get negotiated HTTP version
    pub fn http_version(&self) -> HttpVersion {
        *self.http_version.read()
    }

    /// Set negotiated HTTP version
    pub fn set_http_version(&self, version: HttpVersion) {
        *self.http_version.write() = version;
    }

    /// Get TLS session ID for resumption
    pub fn tls_session_id(&self) -> Option<Bytes> {
        self.tls_session_id.read().clone()
    }

    /// Set TLS session ID
    pub fn set_tls_session_id(&self, session_id: Bytes) {
        *self.tls_session_id.write() = Some(session_id);
    }

    /// Record bytes sent
    pub fn record_bytes_sent(&self, bytes: u64) {
        self.stats.bytes_sent.fetch_add(bytes, Ordering::Relaxed);
        self.stats.record_activity();
    }

    /// Record bytes received
    pub fn record_bytes_received(&self, bytes: u64) {
        self.stats.bytes_received.fetch_add(bytes, Ordering::Relaxed);
        self.stats.record_activity();
    }

    /// Record TLS resumption
    pub fn record_tls_resumption(&self) {
        self.stats.tls_resumptions.fetch_add(1, Ordering::Relaxed);
    }

    /// Record compression ratio (fixed-point x1000)
    pub fn record_compression_ratio(&self, ratio: f32) {
        self.stats.compression_ratio.store(
            (ratio * 1000.0) as u64,
            Ordering::Relaxed
        );
    }

    /// Check if connection is idle (past keep-alive timeout)
    pub fn is_idle(&self) -> bool {
        self.stats.idle_duration() > self.config.keep_alive_timeout
    }

    /// Check if connection is expired (past idle timeout)
    pub fn is_expired(&self) -> bool {
        self.stats.idle_duration() > self.config.idle_timeout
    }

    /// Close connection gracefully
    pub fn close(&self) {
        self.set_state(ConnectionState::Closing);
        // Actual close handled by transport layer
        self.set_state(ConnectionState::Closed);
    }

    /// Force close connection with error
    pub fn force_close(&self, error: HttpError) {
        tracing::error!(connection_id = self.id, %error, "Force closing connection");
        self.set_state(ConnectionState::Error);
    }
}

/// Builder for creating connections
pub struct ConnectionBuilder {
    config: ConnectionConfig,
}

impl ConnectionBuilder {
    pub fn new() -> Self {
        ConnectionBuilder {
            config: ConnectionConfig::default(),
        }
    }

    pub fn max_requests(mut self, max: u32) -> Self {
        self.config.max_requests = max;
        self
    }

    pub fn keep_alive_timeout(mut self, timeout: Duration) -> Self {
        self.config.keep_alive_timeout = timeout;
        self
    }

    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.config.request_timeout = timeout;
        self
    }

    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.config.idle_timeout = timeout;
        self
    }

    pub fn nodelay(mut self, enabled: bool) -> Self {
        self.config.nodelay = enabled;
        self
    }

    pub fn buffer_sizes(mut self, send: usize, recv: usize) -> Self {
        self.config.send_buffer_size = send;
        self.config.recv_buffer_size = recv;
        self
    }

    pub fn fast_path(mut self, config: FastPathConfig) -> Self {
        self.config.fast_path = config;
        self
    }

    pub fn http_version(mut self, version: HttpVersion) -> Self {
        self.config.http_version = version;
        self
    }

    pub fn tls_enabled(mut self, enabled: bool) -> Self {
        self.config.tls_enabled = enabled;
        self
    }

    pub fn alpn_protocols(mut self, protocols: Vec<Vec<u8>>) -> Self {
        self.config.alpn_protocols = protocols;
        self
    }

    pub fn build(self, id: u64, remote_addr: SocketAddr) -> Connection {
        Connection::new(id, remote_addr, self.config)
    }
}

impl Default for ConnectionBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn test_connection_lifecycle() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);
        let conn = Connection::new(1, addr, ConnectionConfig::default());
        
        assert_eq!(conn.state(), ConnectionState::Connecting);
        assert_eq!(conn.id(), 1);
        assert_eq!(conn.remote_addr(), addr);
        
        conn.set_state(ConnectionState::Ready);
        assert_eq!(conn.state(), ConnectionState::Ready);
        assert!(conn.can_accept_request());
        
        conn.increment_request_count();
        assert_eq!(conn.request_count(), 1);
        
        conn.close();
        assert_eq!(conn.state(), ConnectionState::Closed);
        assert!(!conn.can_accept_request());
    }

    #[test]
    fn test_connection_reuse() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);
        let conn = Connection::new(1, addr, ConnectionConfig::default());
        
        assert!(!conn.is_reused());
        
        conn.mark_reused();
        assert!(conn.is_reused());
        
        let stats = conn.stats();
        assert_eq!(stats.keep_alive_hits, 1);
        assert_eq!(stats.keep_alive_misses, 0);
    }

    #[test]
    fn test_connection_builder() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);
        let conn = ConnectionBuilder::new()
            .max_requests(50)
            .keep_alive_timeout(Duration::from_secs(60))
            .http_version(HttpVersion::Http2)
            .tls_enabled(true)
            .build(1, addr);
        
        assert_eq!(conn.config().max_requests, 50);
        assert_eq!(conn.config().keep_alive_timeout, Duration::from_secs(60));
        assert_eq!(conn.http_version(), HttpVersion::Http2);
        assert!(conn.config().tls_enabled);
    }
}