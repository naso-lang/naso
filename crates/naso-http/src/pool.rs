//! Connection pooling with health checks and reuse

use crate::error::{HttpError, Result};
use crate::connection::{Connection, ConnectionConfig, ConnectionState, ConnectionBuilder};
use crate::{SocketAddr, ConnectionStats, HttpVersion};
use dashmap::DashMap;
use parking_lot::RwLock;
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::time::interval;
use tracing::{debug, info, trace, warn};

/// Connection pool configuration
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Maximum total connections
    pub max_connections: usize,
    /// Maximum idle connections per host
    pub max_idle_per_host: usize,
    /// Maximum connections per host
    pub max_per_host: usize,
    /// Idle timeout for connections
    pub idle_timeout: Duration,
    /// Connection timeout
    pub connect_timeout: Duration,
    /// Request timeout
    pub request_timeout: Duration,
    /// Enable keep-alive
    pub keep_alive: bool,
    /// Keep-alive timeout
    pub keep_alive_timeout: Duration,
    /// Health check interval
    pub health_check_interval: Duration,
    /// Enable connection validation before reuse
    pub validate_on_reuse: bool,
    /// Enable TCP_NODELAY
    pub nodelay: bool,
    /// HTTP version preference
    pub http_version: HttpVersion,
    /// Enable TLS
    pub tls_enabled: bool,
}

impl Default for PoolConfig {
    fn default() -> Self {
        PoolConfig {
            max_connections: 100,
            max_idle_per_host: 10,
            max_per_host: 20,
            idle_timeout: Duration::from_secs(90),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(30),
            keep_alive: true,
            keep_alive_timeout: Duration::from_secs(75),
            health_check_interval: Duration::from_secs(30),
            validate_on_reuse: true,
            nodelay: true,
            http_version: HttpVersion::Http11,
            tls_enabled: false,
        }
    }
}

/// Pool statistics
#[derive(Debug, Default)]
pub struct PoolStats {
    pub total_connections: AtomicUsize,
    pub active_connections: AtomicUsize,
    pub idle_connections: AtomicUsize,
    pub connections_created: AtomicU64,
    pub connections_reused: AtomicU64,
    pub connections_failed: AtomicU64,
    pub connections_closed: AtomicU64,
    pub requests_queued: AtomicU64,
    pub requests_completed: AtomicU64,
    pub requests_failed: AtomicU64,
    pub wait_time_total_ms: AtomicU64,
    pub max_wait_time_ms: AtomicU64,
}

impl PoolStats {
    pub fn avg_wait_time_ms(&self) -> f64 {
        let completed = self.requests_completed.load(Ordering::Relaxed);
        if completed == 0 { 0.0 } else {
            self.wait_time_total_ms.load(Ordering::Relaxed) as f64 / completed as f64
        }
    }

    pub fn reuse_rate(&self) -> f64 {
        let total = self.connections_created.load(Ordering::Relaxed) + self.connections_reused.load(Ordering::Relaxed);
        if total == 0 { 0.0 } else {
            self.connections_reused.load(Ordering::Relaxed) as f64 / total as f64
        }
    }
}

/// Pooled connection wrapper
pub struct PooledConnection {
    connection: Option<Connection>,
    pool: Arc<ConnectionPool>,
    host_key: HostKey,
    acquired_at: Instant,
    returned: AtomicBool,
}

impl PooledConnection {
    fn new(connection: Connection, pool: Arc<ConnectionPool>, host_key: HostKey) -> Self {
        PooledConnection {
            connection: Some(connection),
            pool,
            host_key,
            acquired_at: Instant::now(),
            returned: AtomicBool::new(false),
        }
    }

    /// Get reference to underlying connection
    pub fn connection(&self) -> &Connection {
        self.connection.as_ref().unwrap()
    }

    /// Get mutable reference to underlying connection
    pub fn connection_mut(&mut self) -> &mut Connection {
        self.connection.as_mut().unwrap()
    }

    /// Check if connection is healthy
    pub async fn is_healthy(&self) -> bool {
        self.connection.as_ref().unwrap().state().is_active() && !self.connection.as_ref().unwrap().is_idle()
    }

    /// Get host key
    pub fn host_key(&self) -> &HostKey {
        &self.host_key
    }

    /// Get acquisition time
    pub fn acquired_at(&self) -> Instant {
        self.acquired_at
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        if !self.returned.load(Ordering::Relaxed) {
            // Return to pool automatically
            if let Some(conn) = self.connection.take() {
                self.pool.return_connection(self.host_key.clone(), conn);
            }
        }
    }
}

/// Host key for connection pooling
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct HostKey {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub http_version: HttpVersion,
}

impl HostKey {
    pub fn new(host: String, port: u16, tls: bool, http_version: HttpVersion) -> Self {
        HostKey { host, port, tls, http_version }
    }

    pub fn from_url(url: &str) -> Result<Self> {
        // Simplified URL parsing
        let url = url.trim_start_matches("http://").trim_start_matches("https://");
        let tls = url.starts_with("https://");
        let parts: Vec<&str> = url.split('/').next().unwrap_or("").split(':').collect();
        let host = parts[0].to_string();
        let port = parts.get(1).and_then(|p| p.parse().ok()).unwrap_or(if tls { 443 } else { 80 });
        Ok(HostKey::new(host, port, tls, HttpVersion::Http11))
    }
}

/// Connection pool with per-host isolation
pub struct ConnectionPool {
    config: PoolConfig,
    stats: PoolStats,
    /// Idle connections per host
    idle_connections: DashMap<HostKey, VecDeque<Connection>>,
    /// Active connections per host (for limit tracking)
    active_counts: DashMap<HostKey, AtomicUsize>,
    /// Semaphore for limiting total connections
    semaphore: Arc<Semaphore>,
    /// Background maintenance task handle
    maintenance_handle: RwLock<Option<tokio::task::JoinHandle<()>>>,
}

impl ConnectionPool {
    /// Create new connection pool
    pub fn new(config: PoolConfig) -> Self {
        let semaphore = Arc::new(Semaphore::new(config.max_connections));
        
        ConnectionPool {
            config,
            stats: PoolStats::default(),
            idle_connections: DashMap::new(),
            active_counts: DashMap::new(),
            semaphore,
            maintenance_handle: RwLock::new(None),
        }
    }

    /// Start background maintenance task
    pub fn start_maintenance(self: &Arc<Self>) {
        let pool = Arc::clone(self);
        let health_check_interval = self.config.health_check_interval;
        
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(health_check_interval);
            loop {
                interval.tick().await;
                pool.run_maintenance().await;
            }
        });
        
        *self.maintenance_handle.write() = Some(handle);
    }

    /// Stop background maintenance task
    pub fn stop_maintenance(&self) {
        if let Some(handle) = self.maintenance_handle.write().take() {
            handle.abort();
        }
    }

    /// Get a connection from the pool
    pub async fn get_connection(self: &Arc<Self>, host_key: HostKey) -> Result<PooledConnection> {
        let wait_start = Instant::now();
        
        // Acquire semaphore permit
        let _permit = self.semaphore.acquire().await
            .map_err(|_| HttpError::PoolExhausted)?;

        // Try to get idle connection
        if let Some(mut conn) = self.try_get_idle_connection(&host_key).await {
            if self.config.validate_on_reuse {
                if !conn.is_healthy().await {
                    // Connection unhealthy, create new one
                    debug!(?host_key, "Idle connection unhealthy, creating new");
                } else {
                    conn.mark_reused();
                    self.stats.connections_reused.fetch_add(1, Ordering::Relaxed);
                    self.increment_active(&host_key);
                    self.stats.active_connections.fetch_add(1, Ordering::Relaxed);
                    self.stats.idle_connections.fetch_sub(1, Ordering::Relaxed);
                    
                    let wait_ms = wait_start.elapsed().as_millis() as u64;
                    self.stats.wait_time_total_ms.fetch_add(wait_ms, Ordering::Relaxed);
                    self.stats.max_wait_time_ms.fetch_max(wait_ms, Ordering::Relaxed);
                    
                    return Ok(PooledConnection::new(conn, Arc::clone(self), host_key));
                }
            } else {
                conn.mark_reused();
                self.stats.connections_reused.fetch_add(1, Ordering::Relaxed);
                self.increment_active(&host_key);
                self.stats.active_connections.fetch_add(1, Ordering::Relaxed);
                self.stats.idle_connections.fetch_sub(1, Ordering::Relaxed);
                
                let wait_ms = wait_start.elapsed().as_millis() as u64;
                self.stats.wait_time_total_ms.fetch_add(wait_ms, Ordering::Relaxed);
                self.stats.max_wait_time_ms.fetch_max(wait_ms, Ordering::Relaxed);
                
                return Ok(PooledConnection::new(conn, Arc::clone(self), host_key));
            }
        }

        // Create new connection
        let conn = self.create_connection(&host_key).await?;
        conn.mark_new();
        self.stats.connections_created.fetch_add(1, Ordering::Relaxed);
        self.increment_active(&host_key);
        self.stats.active_connections.fetch_add(1, Ordering::Relaxed);
        
        let wait_ms = wait_start.elapsed().as_millis() as u64;
        self.stats.wait_time_total_ms.fetch_add(wait_ms, Ordering::Relaxed);
        self.stats.max_wait_time_ms.fetch_max(wait_ms, Ordering::Relaxed);
        
        Ok(PooledConnection::new(conn, Arc::clone(self), host_key))
    }

    /// Try to get an idle connection
    async fn try_get_idle_connection(&self, host_key: &HostKey) -> Option<Connection> {
        if let Some(mut deque) = self.idle_connections.get_mut(host_key) {
            while let Some(conn) = deque.pop_front() {
                if conn.state().is_active() && !conn.is_idle() {
                    return Some(conn);
                } else {
                    // Connection expired, close it
                    conn.close();
                    self.stats.connections_closed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        None
    }

    /// Create a new connection
    async fn create_connection(&self, host_key: &HostKey) -> Result<Connection> {
        // In real implementation, would establish TCP/TLS connection
        // For now, create a mock connection
        let addr = SocketAddr::new(
            host_key.host.parse().unwrap_or(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
            host_key.port
        );

        let conn_config = ConnectionConfig {
            max_requests: self.config.max_per_host as u32,
            keep_alive_timeout: self.config.keep_alive_timeout,
            request_timeout: self.config.request_timeout,
            idle_timeout: self.config.idle_timeout,
            nodelay: self.config.nodelay,
            http_version: host_key.http_version,
            tls_enabled: host_key.tls,
            ..Default::default()
        };

        let connection = ConnectionBuilder::new()
            .max_requests(self.config.max_per_host as u32)
            .keep_alive_timeout(self.config.keep_alive_timeout)
            .request_timeout(self.config.request_timeout)
            .idle_timeout(self.config.idle_timeout)
            .nodelay(self.config.nodelay)
            .http_version(host_key.http_version)
            .tls_enabled(host_key.tls)
            .build(rand::random(), addr);

        Ok(connection)
    }

    /// Return a connection to the pool
    pub fn return_connection(&self, host_key: HostKey, connection: Connection) {
        let returned = connection.request_count() > 0;
        
        self.decrement_active(&host_key);
        self.stats.active_connections.fetch_sub(1, Ordering::Relaxed);
        self.stats.requests_completed.fetch_add(1, Ordering::Relaxed);

        // Check if connection should be kept alive
        if returned && connection.state().is_active() && self.should_keep_alive(&connection) {
            // Check per-host idle limit
            let mut should_store = true;
            if let Some(mut deque) = self.idle_connections.get_mut(&host_key) {
                if deque.len() >= self.config.max_idle_per_host {
                    should_store = false;
                } else {
                    deque.push_back(connection);
                }
            } else {
                let mut deque = VecDeque::new();
                deque.push_back(connection);
                self.idle_connections.insert(host_key.clone(), deque);
            }
            
            if should_store {
                self.stats.idle_connections.fetch_add(1, Ordering::Relaxed);
            } else {
                // Too many idle connections, close this one
                // (connection already dropped)
                self.stats.connections_closed.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            // Close connection
            self.stats.connections_closed.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Check if connection should be kept alive
    fn should_keep_alive(&self, connection: &Connection) -> bool {
        self.config.keep_alive
            && connection.can_accept_request()
            && !connection.is_idle()
    }

    /// Increment active count for host
    fn increment_active(&self, host_key: &HostKey) {
        let count = self.active_counts.entry(host_key.clone()).or_insert_with(|| AtomicUsize::new(0));
        count.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrement active count for host
    fn decrement_active(&self, host_key: &HostKey) {
        if let Some(count) = self.active_counts.get(host_key) {
            count.fetch_sub(1, Ordering::Relaxed);
            if count.load(Ordering::Relaxed) == 0 {
                self.active_counts.remove(host_key);
            }
        }
    }

    /// Get active connection count for host
    pub fn active_count(&self, host_key: &HostKey) -> usize {
        self.active_counts.get(host_key)
            .map(|c| c.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// Get idle connection count for host
    pub fn idle_count(&self, host_key: &HostKey) -> usize {
        self.idle_connections.get(host_key)
            .map(|d| d.len())
            .unwrap_or(0)
    }

    /// Run maintenance: close expired connections, health checks
    async fn run_maintenance(&self) {
        // Close expired idle connections
        let mut expired_keys = Vec::new();
        
        for mut entry in self.idle_connections.iter_mut() {
            let host_key = entry.key().clone();
            let deque = entry.value_mut();
            
            deque.retain(|conn| {
                if conn.is_expired() {
                    conn.close();
                    self.stats.connections_closed.fetch_add(1, Ordering::Relaxed);
                    false
                } else {
                    true
                }
            });
            
            if deque.is_empty() {
                expired_keys.push(host_key);
            }
        }
        
        for key in expired_keys {
            self.idle_connections.remove(&key);
        }

        // Update stats
        self.stats.total_connections.store(
            self.active_counts.iter().map(|c| c.load(Ordering::Relaxed)).sum::<usize>() +
            self.idle_connections.iter().map(|d| d.len()).sum::<usize>(),
            Ordering::Relaxed
        );
        
        self.stats.idle_connections.store(
            self.idle_connections.iter().map(|d| d.len()).sum::<usize>(),
            Ordering::Relaxed
        );
        
        trace!("Pool maintenance completed");
    }

    /// Get pool statistics
    pub fn stats(&self) -> PoolStatsSnapshot {
        PoolStatsSnapshot {
            total_connections: self.stats.total_connections.load(Ordering::Relaxed),
            active_connections: self.stats.active_connections.load(Ordering::Relaxed),
            idle_connections: self.stats.idle_connections.load(Ordering::Relaxed),
            connections_created: self.stats.connections_created.load(Ordering::Relaxed),
            connections_reused: self.stats.connections_reused.load(Ordering::Relaxed),
            connections_failed: self.stats.connections_failed.load(Ordering::Relaxed),
            connections_closed: self.stats.connections_closed.load(Ordering::Relaxed),
            requests_queued: self.stats.requests_queued.load(Ordering::Relaxed),
            requests_completed: self.stats.requests_completed.load(Ordering::Relaxed),
            requests_failed: self.stats.requests_failed.load(Ordering::Relaxed),
            avg_wait_time_ms: self.stats.avg_wait_time_ms(),
            max_wait_time_ms: self.stats.max_wait_time_ms.load(Ordering::Relaxed),
            reuse_rate: self.stats.reuse_rate(),
        }
    }

    /// Clear all connections
    pub async fn clear(&self) {
        for entry in self.idle_connections.iter() {
            for conn in entry.value() {
                conn.close();
            }
        }
        self.idle_connections.clear();
        self.active_counts.clear();
        self.stats.connections_closed.fetch_add(
            self.stats.total_connections.load(Ordering::Relaxed) as u64,
            Ordering::Relaxed
        );
    }

    /// Get configuration
    pub fn config(&self) -> &PoolConfig {
        &self.config
    }
}

/// Pool statistics snapshot (for reporting)
#[derive(Debug, Clone)]
pub struct PoolStatsSnapshot {
    pub total_connections: usize,
    pub active_connections: usize,
    pub idle_connections: usize,
    pub connections_created: u64,
    pub connections_reused: u64,
    pub connections_failed: u64,
    pub connections_closed: u64,
    pub requests_queued: u64,
    pub requests_completed: u64,
    pub requests_failed: u64,
    pub avg_wait_time_ms: f64,
    pub max_wait_time_ms: u64,
    pub reuse_rate: f64,
}

impl Drop for ConnectionPool {
    fn drop(&mut self) {
        self.stop_maintenance();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HttpVersion;

    #[test]
    fn test_pool_config_default() {
        let config = PoolConfig::default();
        assert_eq!(config.max_connections, 100);
        assert_eq!(config.max_idle_per_host, 10);
        assert!(config.keep_alive);
    }

    #[test]
    fn test_host_key_from_url() {
        let key = HostKey::from_url("http://example.com:8080/path").unwrap();
        assert_eq!(key.host, "example.com");
        assert_eq!(key.port, 8080);
        assert!(!key.tls);
        
        let key = HostKey::from_url("https://api.example.com/").unwrap();
        assert_eq!(key.host, "api.example.com");
        assert_eq!(key.port, 443);
        assert!(key.tls);
    }

    #[test]
    fn test_pool_stats() {
        let stats = PoolStats::default();
        stats.connections_created.fetch_add(10, Ordering::Relaxed);
        stats.connections_reused.fetch_add(90, Ordering::Relaxed);
        
        assert_eq!(stats.reuse_rate(), 0.9);
    }

    #[tokio::test]
    async fn test_pool_basic() {
        let pool = ConnectionPool::new(PoolConfig::default());
        
        let host_key = HostKey::new("example.com".to_string(), 80, false, HttpVersion::Http11);
        let conn = pool.get_connection(host_key.clone()).await.unwrap();
        
        assert_eq!(pool.active_count(&host_key), 1);
        assert_eq!(pool.idle_count(&host_key), 0);
        
        drop(conn); // Return to pool
        
        // Give time for return
        tokio::time::sleep(Duration::from_millis(10)).await;
        
        assert_eq!(pool.active_count(&host_key), 0);
        assert_eq!(pool.idle_count(&host_key), 1);
    }
}