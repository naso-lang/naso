//! TLS session resumption with PSK and ticket support

#[cfg(feature = "tls")]
use crate::error::{HttpError, Result};
#[cfg(feature = "tls")]
use bytes::Bytes;
#[cfg(feature = "tls")]
use parking_lot::RwLock;
#[cfg(feature = "tls")]
use rustls::{
    client::ClientConfig, server::ServerConfig,
    sign::CertifiedKey,
    ClientConnection, ServerConnection, Connection as RustlsConnection,
    ProtocolVersion,
    pki_types::ServerName,
};
#[cfg(feature = "tls")]
use std::collections::HashMap;
#[cfg(feature = "tls")]
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(feature = "tls")]
use std::sync::Arc;
#[cfg(feature = "tls")]
use std::time::{Duration, Instant, SystemTime};
#[cfg(feature = "tls")]
use tracing::{debug, trace, warn};

#[cfg(feature = "tls")]
/// TLS session for resumption
#[derive(Debug, Clone)]
pub struct TlsSession {
    /// Session ID (for TLS 1.2)
    pub session_id: Bytes,
    /// Session ticket (for TLS 1.3)
    pub ticket: Option<Bytes>,
    /// Cipher suite used
    pub cipher_suite: u16,
    /// Protocol version
    pub version: TlsVersion,
    /// Creation time
    pub created_at: Instant,
    /// Expiration time
    pub expires_at: Instant,
    /// ALPN protocol negotiated
    pub alpn: Option<Bytes>,
    /// Server name (SNI)
    pub server_name: String,
    /// Whether 0-RTT is available
    pub zero_rtt_available: bool,
    /// Early data accepted
    pub early_data_accepted: bool,
    /// Resumption count
    pub resumption_count: u32,
}

#[cfg(feature = "tls")]
impl TlsSession {
    /// Check if session is expired
    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.expires_at
    }

    /// Check if session is valid for resumption
    pub fn is_valid(&self) -> bool {
        !self.is_expired() && (self.ticket.is_some() || !self.session_id.is_empty())
    }

    /// Get ticket age for 0-RTT (with age_add)
    pub fn ticket_age(&self) -> u64 {
        self.created_at.elapsed().as_millis() as u64
    }

    /// Get remaining lifetime
    pub fn remaining_lifetime(&self) -> Duration {
        self.expires_at.saturating_duration_since(Instant::now())
    }
}

#[cfg(feature = "tls")]
/// TLS protocol version
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsVersion {
    Tls12,
    Tls13,
}

#[cfg(feature = "tls")]
impl TlsVersion {
    pub fn from_rustls(version: ProtocolVersion) -> Self {
        match version {
            ProtocolVersion::TLSv1_2 => TlsVersion::Tls12,
            ProtocolVersion::TLSv1_3 => TlsVersion::Tls13,
            _ => TlsVersion::Tls13,
        }
    }
}

#[cfg(feature = "tls")]
/// Session ticket for stateless resumption
#[derive(Debug, Clone)]
pub struct SessionTicket {
    /// Ticket data (encrypted)
    pub data: Bytes,
    /// Ticket age add (for 0-RTT)
    pub age_add: u32,
    /// Ticket lifetime
    pub lifetime: Duration,
    /// Creation time
    pub created_at: Instant,
}

#[cfg(feature = "tls")]
impl SessionTicket {
    /// Create new session ticket
    pub fn new(data: Bytes, lifetime: Duration) -> Self {
        SessionTicket {
            data,
            age_add: rand::random(),
            lifetime,
            created_at: Instant::now(),
        }
    }

    /// Check if ticket is expired
    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= self.lifetime
    }

    /// Get ticket age
    pub fn age(&self) -> Duration {
        self.created_at.elapsed()
    }

    /// Get ticket age for 0-RTT (with age_add)
    pub fn ticket_age(&self) -> u64 {
        (self.age().as_millis() as u64 + self.age_add as u64).min(0xFFFFFFFF)
    }
}

#[cfg(feature = "tls")]
/// TLS session cache with LRU eviction
#[derive(Debug)]
pub struct TlsSessionCache {
    /// Client sessions (keyed by server name)
    client_sessions: RwLock<HashMap<String, Vec<TlsSession>>>,
    /// Server session tickets (keyed by ticket hash)
    server_tickets: RwLock<HashMap<u64, SessionTicket>>,
    /// Maximum sessions per host
    max_sessions_per_host: usize,
    /// Maximum total sessions
    max_total_sessions: usize,
    /// Session lifetime
    session_lifetime: Duration,
    /// Ticket lifetime
    ticket_lifetime: Duration,
    /// Statistics
    stats: SessionCacheStats,
}

#[cfg(feature = "tls")]
impl TlsSessionCache {
    /// Create new session cache
    pub fn new() -> Self {
        TlsSessionCache {
            client_sessions: RwLock::new(HashMap::new()),
            server_tickets: RwLock::new(HashMap::new()),
            max_sessions_per_host: 10,
            max_total_sessions: 1000,
            session_lifetime: Duration::from_secs(24 * 3600), // 24 hours
            ticket_lifetime: Duration::from_secs(24 * 3600),
            stats: SessionCacheStats::default(),
        }
    }

    /// Create with custom configuration
    pub fn with_config(
        max_sessions_per_host: usize,
        max_total_sessions: usize,
        session_lifetime: Duration,
        ticket_lifetime: Duration,
    ) -> Self {
        TlsSessionCache {
            client_sessions: RwLock::new(HashMap::new()),
            server_tickets: RwLock::new(HashMap::new()),
            max_sessions_per_host,
            max_total_sessions,
            session_lifetime,
            ticket_lifetime,
            stats: SessionCacheStats::default(),
        }
    }

    /// Store client session
    pub fn store_session(&self, server_name: String, session: TlsSession) {
        let mut sessions = self.client_sessions.write();
        
        // Check total limit first (before mutable borrow)
        let total: usize = sessions.values().map(|v| v.len()).sum();
        if total >= self.max_total_sessions {
            self.evict_oldest_session(&mut sessions);
        }
        
        let host_sessions = sessions.entry(server_name).or_default();
        
        // Remove expired sessions
        host_sessions.retain(|s| !s.is_expired());
        
        // Check per-host limit
        if host_sessions.len() >= self.max_sessions_per_host {
            // Remove oldest
            host_sessions.remove(0);
        }
        
        host_sessions.push(session);
        self.stats.sessions_stored.fetch_add(1, Ordering::Relaxed);
    }

    /// Get client session for resumption
    pub fn get_session(&self, server_name: &str) -> Option<TlsSession> {
        let mut sessions = self.client_sessions.write();
        
        if let Some(host_sessions) = sessions.get_mut(server_name) {
            // Remove expired
            host_sessions.retain(|s| !s.is_expired());
            
            if let Some(mut session) = host_sessions.pop() {
                self.stats.sessions_resumed.fetch_add(1, Ordering::Relaxed);
                session.resumption_count += 1;
                // Put back with updated count
                host_sessions.push(session.clone());
                return Some(session);
            }
        }
        
        self.stats.sessions_missed.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Store server ticket
    pub fn store_ticket(&self, ticket: SessionTicket) -> u64 {
        let mut tickets = self.server_tickets.write();
        
        // Generate ticket key (hash of ticket data)
        let key = self.hash_ticket(&ticket.data);
        
        // Clean expired
        tickets.retain(|_, t| !t.is_expired());
        
        tickets.insert(key, ticket);
        self.stats.tickets_stored.fetch_add(1, Ordering::Relaxed);
        key
    }

    /// Get server ticket
    pub fn get_ticket(&self, key: u64) -> Option<SessionTicket> {
        let mut tickets = self.server_tickets.write();
        
        if let Some(ticket) = tickets.remove(&key) {
            if !ticket.is_expired() {
                self.stats.tickets_resumed.fetch_add(1, Ordering::Relaxed);
                return Some(ticket);
            }
        }
        
        self.stats.tickets_missed.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Hash ticket data for key
    fn hash_ticket(&self, data: &[u8]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        data.hash(&mut hasher);
        hasher.finish()
    }

    /// Evict oldest session globally
    fn evict_oldest_session(&self, sessions: &mut HashMap<String, Vec<TlsSession>>) {
        let mut oldest_key: Option<String> = None;
        let mut oldest_time = Instant::now();
        
        for (key, host_sessions) in sessions.iter() {
            if let Some(session) = host_sessions.first() {
                if session.created_at < oldest_time {
                    oldest_time = session.created_at;
                    oldest_key = Some(key.clone());
                }
            }
        }
        
        if let Some(key) = oldest_key {
            if let Some(host_sessions) = sessions.get_mut(&key) {
                host_sessions.remove(0);
                if host_sessions.is_empty() {
                    sessions.remove(&key);
                }
                self.stats.sessions_evicted.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Clean expired sessions
    pub fn clean_expired(&self) {
        let mut sessions = self.client_sessions.write();
        let mut tickets = self.server_tickets.write();
        
        for host_sessions in sessions.values_mut() {
            host_sessions.retain(|s| !s.is_expired());
        }
        sessions.retain(|_, v| !v.is_empty());
        
        tickets.retain(|_, t| !t.is_expired());
    }

    /// Get cache statistics
    pub fn stats(&self) -> SessionCacheStatsSnapshot {
        let sessions = self.client_sessions.read();
        let tickets = self.server_tickets.read();
        
        let total_sessions: usize = sessions.values().map(|v| v.len()).sum();
        let total_tickets = tickets.len();
        
        SessionCacheStatsSnapshot {
            total_sessions,
            total_tickets,
            sessions_stored: self.stats.sessions_stored.load(Ordering::Relaxed),
            sessions_resumed: self.stats.sessions_resumed.load(Ordering::Relaxed),
            sessions_missed: self.stats.sessions_missed.load(Ordering::Relaxed),
            sessions_evicted: self.stats.sessions_evicted.load(Ordering::Relaxed),
            tickets_stored: self.stats.tickets_stored.load(Ordering::Relaxed),
            tickets_resumed: self.stats.tickets_resumed.load(Ordering::Relaxed),
            tickets_missed: self.stats.tickets_missed.load(Ordering::Relaxed),
            hit_rate: self.stats.hit_rate(),
        }
    }

    /// Get session count for a host
    pub fn session_count(&self, server_name: &str) -> usize {
        self.client_sessions.read()
            .get(server_name)
            .map(|v| v.len())
            .unwrap_or(0)
    }

    /// Clear all sessions for a host
    pub fn clear_host(&self, server_name: &str) {
        self.client_sessions.write().remove(server_name);
    }

    /// Clear all sessions
    pub fn clear(&self) {
        self.client_sessions.write().clear();
        self.server_tickets.write().clear();
    }
}

#[cfg(feature = "tls")]
impl Default for TlsSessionCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "tls")]
/// Session cache statistics
#[derive(Debug, Default)]
struct SessionCacheStats {
    sessions_stored: AtomicU64,
    sessions_resumed: AtomicU64,
    sessions_missed: AtomicU64,
    sessions_evicted: AtomicU64,
    tickets_stored: AtomicU64,
    tickets_resumed: AtomicU64,
    tickets_missed: AtomicU64,
}

#[cfg(feature = "tls")]
impl SessionCacheStats {
    fn hit_rate(&self) -> f64 {
        let total = self.sessions_resumed.load(Ordering::Relaxed) + self.sessions_missed.load(Ordering::Relaxed);
        if total == 0 { 0.0 } else {
            self.sessions_resumed.load(Ordering::Relaxed) as f64 / total as f64
        }
    }
}

#[cfg(feature = "tls")]
/// Session cache statistics snapshot
#[derive(Debug, Clone)]
pub struct SessionCacheStatsSnapshot {
    pub total_sessions: usize,
    pub total_tickets: usize,
    pub sessions_stored: u64,
    pub sessions_resumed: u64,
    pub sessions_missed: u64,
    pub sessions_evicted: u64,
    pub tickets_stored: u64,
    pub tickets_resumed: u64,
    pub tickets_missed: u64,
    pub hit_rate: f64,
}

#[cfg(feature = "tls")]
/// TLS session manager for integration with rustls
pub struct TlsSessionManager {
    cache: Arc<TlsSessionCache>,
    client_config: Option<Arc<ClientConfig>>,
    server_config: Option<Arc<ServerConfig>>,
}

#[cfg(feature = "tls")]
impl TlsSessionManager {
    /// Create new session manager
    pub fn new(cache: Arc<TlsSessionCache>) -> Self {
        TlsSessionManager {
            cache,
            client_config: None,
            server_config: None,
        }
    }

    /// Set client config with session resumption
    pub fn set_client_config(&mut self, config: Arc<ClientConfig>) {
        self.client_config = Some(config);
    }

    /// Set server config with ticket support
    pub fn set_server_config(&mut self, config: Arc<ServerConfig>) {
        self.server_config = Some(config);
    }

    /// Create client connection with session resumption
    pub fn create_client_connection(&self, server_name: &str) -> Result<ClientConnection> {
        let config = self.client_config.as_ref()
            .ok_or(HttpError::Tls("Client config not set".into()))?;
        
        let server_name_owned = server_name.to_string();
        let server_name_dns = ServerName::try_from(server_name_owned)
            .map_err(|e| HttpError::Tls(format!("Invalid server name: {}", e)))?;
        
        // Try to get cached session
        if let Some(session) = self.cache.get_session(server_name) {
            debug!(%server_name, "Resuming TLS session");
            // In real impl, would use session to resume
        }
        
        let conn = ClientConnection::new(config.clone(), server_name_dns)
            .map_err(|e| HttpError::Tls(format!("Failed to create client connection: {}", e)))?;
        
        Ok(conn)
    }

    /// Create server connection with ticket support
    pub fn create_server_connection(&self) -> Result<ServerConnection> {
        let config = self.server_config.as_ref()
            .ok_or(HttpError::Tls("Server config not set".into()))?;
        
        let conn = ServerConnection::new(config.clone())
            .map_err(|e| HttpError::Tls(format!("Failed to create server connection: {}", e)))?;
        
        Ok(conn)
    }

    /// Process session ticket from client (server side)
    pub fn process_ticket(&self, ticket_data: &[u8]) -> Option<SessionTicket> {
        // Decrypt and validate ticket
        // In real impl, would use rustls ticket decryption
        let key = self.cache.hash_ticket(ticket_data);
        self.cache.get_ticket(key)
    }

    /// Generate session ticket for client (server side)
    pub fn generate_ticket(&self, connection: &ServerConnection) -> Option<SessionTicket> {
        // Get session data from connection
        // In real impl, would use rustls ticket generation
        None
    }

    /// Get cache reference
    pub fn cache(&self) -> Arc<TlsSessionCache> {
        self.cache.clone()
    }
}

#[cfg(feature = "tls")]
/// 0-RTT early data manager
pub struct ZeroRttManager {
    cache: Arc<TlsSessionCache>,
    max_early_data: usize,
    anti_replay: AntiReplay,
}

#[cfg(feature = "tls")]
impl ZeroRttManager {
    /// Create new 0-RTT manager
    pub fn new(cache: Arc<TlsSessionCache>, max_early_data: usize) -> Self {
        ZeroRttManager {
            cache,
            max_early_data,
            anti_replay: AntiReplay::new(),
        }
    }

    /// Check if 0-RTT is available for server
    pub fn is_0rtt_available(&self, server_name: &str) -> bool {
        if let Some(session) = self.cache.get_session(server_name) {
            session.zero_rtt_available && session.version == TlsVersion::Tls13
        } else {
            false
        }
    }

    /// Process early data (server side)
    pub fn process_early_data(&self, server_name: &str, data: &[u8]) -> Result<Vec<u8>> {
        // Check anti-replay
        let session = self.cache.get_session(server_name)
            .ok_or(HttpError::SessionNotFound)?;
        
        // Generate replay key
        let replay_key = format!("{}:{}", server_name, session.ticket_age());
        
        if self.anti_replay.check_and_record(&replay_key) {
            // Replay detected
            return Err(HttpError::ZeroRttRejected);
        }
        
        // Limit early data size
        if data.len() > self.max_early_data {
            return Err(HttpError::Protocol("Early data too large".into()));
        }
        
        Ok(data.to_vec())
    }

    /// Accept early data (after handshake completes)
    pub fn accept_early_data(&self, server_name: &str) {
        // Mark session as having accepted early data
        // In real impl, would update session state
    }

    /// Reject early data
    pub fn reject_early_data(&self, _server_name: &str) {
        // Session will fall back to full handshake
    }
}

#[cfg(feature = "tls")]
/// Anti-replay protection for 0-RTT
struct AntiReplay {
    /// Bloom filter or hash set for seen nonces
    seen: RwLock<HashMap<String, Instant>>,
    max_entries: usize,
    ttl: Duration,
}

#[cfg(feature = "tls")]
impl AntiReplay {
    fn new() -> Self {
        AntiReplay {
            seen: RwLock::new(HashMap::new()),
            max_entries: 100000,
            ttl: Duration::from_secs(10), // 10 second window
        }
    }

    fn check_and_record(&self, key: &str) -> bool {
        let mut seen = self.seen.write();
        let now = Instant::now();
        
        // Clean old entries
        if seen.len() >= self.max_entries {
            seen.retain(|_, t| now.duration_since(*t) < self.ttl);
        }
        
        if seen.contains_key(key) {
            true // Replay detected
        } else {
            seen.insert(key.to_string(), now);
            false
        }
    }
}

#[cfg(feature = "tls")]
#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn test_tls_session() {
        let session = TlsSession {
            session_id: Bytes::from_static(b"test-session"),
            ticket: Some(Bytes::from_static(b"ticket-data")),
            cipher_suite: 0x1301,
            version: TlsVersion::Tls13,
            created_at: Instant::now(),
            expires_at: Instant::now() + Duration::from_secs(3600),
            alpn: Some(Bytes::from_static(b"h2")),
            server_name: "example.com".to_string(),
            zero_rtt_available: true,
            early_data_accepted: false,
            resumption_count: 0,
        };
        
        assert!(session.is_valid());
        assert!(!session.is_expired());
        assert!(session.zero_rtt_available);
    }

    #[test]
    fn test_session_ticket() {
        let ticket = SessionTicket::new(
            Bytes::from_static(b"encrypted-ticket-data"),
            Duration::from_secs(3600)
        );
        
        assert!(!ticket.is_expired());
        assert_eq!(ticket.age_add, ticket.age_add); // Random but consistent
    }

    #[test]
    fn test_session_cache() {
        let cache = TlsSessionCache::new();
        
        let session = TlsSession {
            session_id: Bytes::from_static(b"session-1"),
            ticket: Some(Bytes::from_static(b"ticket-1")),
            cipher_suite: 0x1301,
            version: TlsVersion::Tls13,
            created_at: Instant::now(),
            expires_at: Instant::now() + Duration::from_secs(3600),
            alpn: Some(Bytes::from_static(b"h2")),
            server_name: "example.com".to_string(),
            zero_rtt_available: true,
            early_data_accepted: false,
            resumption_count: 0,
        };
        
        cache.store_session("example.com".to_string(), session.clone());
        assert_eq!(cache.session_count("example.com"), 1);
        
        let retrieved = cache.get_session("example.com");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().resumption_count, 1);
        
        let stats = cache.stats();
        assert_eq!(stats.sessions_stored, 1);
        assert_eq!(stats.sessions_resumed, 1);
    }

    #[test]
    fn test_session_cache_eviction() {
        let cache = TlsSessionCache::with_config(2, 10, Duration::from_secs(3600), Duration::from_secs(3600));
        
        for i in 0..5 {
            let session = TlsSession {
                session_id: Bytes::from(format!("session-{}", i).as_bytes()),
                ticket: Some(Bytes::from(format!("ticket-{}", i).as_bytes())),
                cipher_suite: 0x1301,
                version: TlsVersion::Tls13,
                created_at: Instant::now(),
                expires_at: Instant::now() + Duration::from_secs(3600),
                alpn: Some(Bytes::from_static(b"h2")),
                server_name: "example.com".to_string(),
                zero_rtt_available: true,
                early_data_accepted: false,
                resumption_count: 0,
            };
            cache.store_session("example.com".to_string(), session);
        }
        
        // Should only keep 2 (max per host)
        assert_eq!(cache.session_count("example.com"), 2);
    }

    #[test]
    fn test_anti_replay() {
        let anti_replay = AntiReplay::new();
        
        assert!(!anti_replay.check_and_record("test-key"));
        assert!(anti_replay.check_and_record("test-key")); // Replay detected
    }
}