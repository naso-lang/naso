//! HTTP server with connection lifecycle management

use crate::error::{HttpError, Result};
use crate::connection::{Connection, ConnectionBuilder, ConnectionConfig, ConnectionState};
use crate::pool::{ConnectionPool, PoolConfig};
use crate::tls_session::{TlsSessionCache, TlsSessionManager};
use crate::compression::{CompressionMiddleware, CompressionConfig};
use crate::http1::{Http1Connection, Http1Request, Http1Response, KeepAliveConfig};
#[cfg(feature = "http2")]
use crate::http2::{Http2Connection, Http2Request, Http2Response};
#[cfg(feature = "http3")]
use crate::http3::{Http3Connection, H3Request, H3Response};
use crate::{
    HeaderMap, HttpVersion, ZeroCopyBuffer, HttpMethod,
    ConnectionEvent, ConnectionStats, FastPathConfig,
};
use bytes::Bytes;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{debug, info, trace, warn};

/// Server configuration
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Bind address
    pub bind_addr: SocketAddr,
    /// Connection pool configuration
    pub pool: PoolConfig,
    /// TLS configuration
    pub tls: Option<TlsConfig>,
    /// Keep-alive configuration
    pub keep_alive: KeepAliveConfig,
    /// Fast path configuration
    pub fast_path: FastPathConfig,
    /// Compression configuration
    pub compression: CompressionConfig,
    /// Request timeout
    pub request_timeout: Duration,
    /// Maximum request body size
    pub max_body_size: usize,
    /// Enable HTTP/2
    pub http2_enabled: bool,
    /// Enable HTTP/3
    pub http3_enabled: bool,
    /// Graceful shutdown timeout
    pub shutdown_timeout: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), 8080),
            pool: PoolConfig::default(),
            tls: None,
            keep_alive: KeepAliveConfig::default(),
            fast_path: FastPathConfig::default(),
            compression: CompressionConfig::default(),
            request_timeout: Duration::from_secs(30),
            max_body_size: 10 * 1024 * 1024, // 10 MB
            http2_enabled: true,
            http3_enabled: false,
            shutdown_timeout: Duration::from_secs(30),
        }
    }
}

/// TLS configuration
#[derive(Debug, Clone)]
pub struct TlsConfig {
    /// Certificate chain (PEM)
    pub cert_pem: String,
    /// Private key (PEM)
    pub key_pem: String,
    /// Client CA for mutual TLS
    pub client_ca_pem: Option<String>,
    /// ALPN protocols
    pub alpn_protocols: Vec<Vec<u8>>,
}

/// Request handler trait
pub trait RequestHandler: Send + Sync {
    /// Handle request and return response
    fn handle(&self, request: ServerRequest) -> Result<ServerResponse>;
    
    /// Optional async handler (default implementation calls handle synchronously)
    fn handle_async(&self, request: ServerRequest) -> Result<ServerResponse> {
        self.handle(request)
    }
}

/// Server request
#[derive(Debug, Clone)]
pub struct ServerRequest {
    pub method: HttpMethod,
    pub path: String,
    pub version: HttpVersion,
    pub headers: HeaderMap,
    pub body: ZeroCopyBuffer,
    pub remote_addr: SocketAddr,
    pub connection_id: u64,
    pub tls_resumed: bool,
    pub http_version: HttpVersion,
}

/// Server response
#[derive(Debug, Clone)]
pub struct ServerResponse {
    pub version: HttpVersion,
    pub status: u16,
    pub status_text: String,
    pub headers: HeaderMap,
    pub body: ZeroCopyBuffer,
    pub keep_alive: bool,
}

/// HTTP server
pub struct HttpServer {
    config: ServerConfig,
    handler: Arc<dyn RequestHandler>,
    pool: Arc<ConnectionPool>,
    tls_manager: Option<TlsSessionManager>,
    compression: Mutex<CompressionMiddleware>,
    shutdown_signal: Arc<Mutex<bool>>,
    stats: ServerStats,
}

impl HttpServer {
    /// Create new HTTP server
    pub fn new(config: ServerConfig, handler: Arc<dyn RequestHandler>) -> Result<Self> {
        let pool = Arc::new(ConnectionPool::new(config.pool.clone()));
        pool.start_maintenance();

        let tls_manager = config.tls.as_ref().map(|_| {
            let cache = Arc::new(TlsSessionCache::new());
            let mut manager = TlsSessionManager::new(cache);
            // Would set server config here
            manager
        });

        let compression = Mutex::new(CompressionMiddleware::new(config.compression.clone()));

        Ok(HttpServer {
            config,
            handler,
            pool,
            tls_manager,
            compression,
            shutdown_signal: Arc::new(Mutex::new(false)),
            stats: ServerStats::default(),
        })
    }

    /// Create server with default configuration
    pub fn builder(handler: Arc<dyn RequestHandler>) -> ServerBuilder {
        ServerBuilder::new(handler)
    }

    /// Start server
    pub async fn start(&self) -> Result<()> {
        info!("Starting HTTP server on {}", self.config.bind_addr);
        
        // In real implementation, would bind to socket and accept connections
        // This is a placeholder for the structure
        
        Ok(())
    }

    /// Stop server gracefully
    pub async fn stop(&self) -> Result<()> {
        info!("Stopping HTTP server");
        *self.shutdown_signal.lock().await = true;
        
        // Wait for active connections to finish
        tokio::time::sleep(self.config.shutdown_timeout).await;
        
        self.pool.stop_maintenance();
        self.pool.clear().await;
        
        Ok(())
    }

    /// Handle incoming connection
    async fn handle_connection(&self, stream: tokio::net::TcpStream, remote_addr: SocketAddr) -> Result<()> {
        let connection = ConnectionBuilder::new()
            .keep_alive_timeout(self.config.keep_alive.timeout)
            .max_requests(self.config.keep_alive.max_requests)
            .idle_timeout(self.config.pool.idle_timeout)
            .nodelay(self.config.pool.nodelay)
            .http_version(if self.config.http2_enabled { HttpVersion::Http2 } else { HttpVersion::Http11 })
            .tls_enabled(self.config.tls.is_some())
            .build(rand::random(), remote_addr);

        // Determine protocol via ALPN (if TLS)
        let http_version = if self.config.tls.is_some() && self.config.http2_enabled {
            HttpVersion::Http2
        } else {
            HttpVersion::Http11
        };

        connection.set_http_version(http_version);

        // Handle based on protocol
        match http_version {
            HttpVersion::Http11 | HttpVersion::Http10 => {
                self.handle_http1(connection, stream).await?
            }
            #[cfg(feature = "http2")]
            HttpVersion::Http2 => {
                self.handle_http2(connection, stream).await?
            }
            #[cfg(feature = "http3")]
            HttpVersion::Http3 => {
                self.handle_http3(connection, stream).await?
            }
            #[cfg(not(any(feature = "http2", feature = "http3")))]
            _ => return Err(HttpError::NotImplemented("HTTP/2 and HTTP/3 not enabled".into())),
        }

        Ok(())
    }

    /// Handle HTTP/1.1 connection
    async fn handle_http1(&self, connection: Connection, stream: tokio::net::TcpStream) -> Result<()> {
        let mut http1 = Http1Connection::new(connection, stream.into_std().unwrap());
        
        loop {
            // Fill read buffer
            http1.fill_read_buffer()?;
            
            // Parse request
            if let Some(request) = http1.parse_request()? {
                let server_request = self.convert_request(&request, &http1.connection);
                
                // Handle request
                let response = self.handler.handle_async(server_request)?;
                
                // Convert to HTTP/1.1 response
                let http1_response = self.convert_response(response);
                
                // Send response
                http1.send_response(http1_response)?;
                
                // Check keep-alive
                if !http1.should_keep_alive() {
                    break;
                }
                
                http1.reset_for_next_request();
            } else {
                // Need more data
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        
        http1.shutdown()?;
        Ok(())
    }

    /// Handle HTTP/2 connection
    #[cfg(feature = "http2")]
    async fn handle_http2(&self, _connection: Connection, _stream: tokio::net::TcpStream) -> Result<()> {
        // Would use h2 crate for server
        Err(HttpError::NotImplemented("HTTP/2 server not fully implemented".into()))
    }

    /// Handle HTTP/3 connection
    #[cfg(feature = "http3")]
    async fn handle_http3(&self, _connection: Connection, _stream: tokio::net::TcpStream) -> Result<()> {
        // Would use quinn/h3 crate for server
        Err(HttpError::NotImplemented("HTTP/3 server not fully implemented".into()))
    }

    /// Convert HTTP/1.1 request to server request
    fn convert_request(&self, req: &Http1Request, conn: &Connection) -> ServerRequest {
        ServerRequest {
            method: req.method.parse().unwrap_or(HttpMethod::GET),
            path: req.path.clone(),
            version: req.version,
            headers: req.headers.clone(),
            body: req.body.clone(),
            remote_addr: conn.remote_addr(),
            connection_id: conn.id(),
            tls_resumed: conn.tls_session_id().is_some(),
            http_version: conn.http_version(),
        }
    }

    /// Convert server response to HTTP/1.1 response
    fn convert_response(&self, resp: ServerResponse) -> Http1Response {
        let content_length = if resp.body.is_empty() { None } else { Some(resp.body.len() as u64) };
        Http1Response {
            version: resp.version,
            status: resp.status,
            reason: resp.status_text,
            headers: resp.headers,
            body: resp.body,
            keep_alive: resp.keep_alive,
            content_length,
            chunked: false,
        }
    }

    /// Get server statistics
    pub fn stats(&self) -> ServerStatsSnapshot {
        self.stats.snapshot()
    }

    /// Get connection pool
    pub fn pool(&self) -> &ConnectionPool {
        &self.pool
    }
}

/// Server statistics
#[derive(Debug, Default)]
pub struct ServerStats {
    pub requests_total: AtomicU64,
    pub requests_success: AtomicU64,
    pub requests_error: AtomicU64,
    pub requests_4xx: AtomicU64,
    pub requests_5xx: AtomicU64,
    pub bytes_received: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub active_connections: AtomicUsize,
    pub total_connections: AtomicU64,
    pub tls_resumptions: AtomicU64,
    pub keep_alive_hits: AtomicU64,
    pub compression_ratio: AtomicU64,
}

impl ServerStats {
    pub fn snapshot(&self) -> ServerStatsSnapshot {
        ServerStatsSnapshot {
            requests_total: self.requests_total.load(Ordering::Relaxed),
            requests_success: self.requests_success.load(Ordering::Relaxed),
            requests_error: self.requests_error.load(Ordering::Relaxed),
            requests_4xx: self.requests_4xx.load(Ordering::Relaxed),
            requests_5xx: self.requests_5xx.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            active_connections: self.active_connections.load(Ordering::Relaxed),
            total_connections: self.total_connections.load(Ordering::Relaxed),
            tls_resumptions: self.tls_resumptions.load(Ordering::Relaxed),
            keep_alive_hits: self.keep_alive_hits.load(Ordering::Relaxed),
            compression_ratio: self.compression_ratio.load(Ordering::Relaxed) as f32 / 1000.0,
        }
    }
}

/// Server statistics snapshot
#[derive(Debug, Clone)]
pub struct ServerStatsSnapshot {
    pub requests_total: u64,
    pub requests_success: u64,
    pub requests_error: u64,
    pub requests_4xx: u64,
    pub requests_5xx: u64,
    pub bytes_received: u64,
    pub bytes_sent: u64,
    pub active_connections: usize,
    pub total_connections: u64,
    pub tls_resumptions: u64,
    pub keep_alive_hits: u64,
    pub compression_ratio: f32,
}

/// Server builder
pub struct ServerBuilder {
    config: ServerConfig,
    handler: Option<Arc<dyn RequestHandler>>,
}

impl ServerBuilder {
    pub fn new(handler: Arc<dyn RequestHandler>) -> Self {
        ServerBuilder {
            config: ServerConfig::default(),
            handler: Some(handler),
        }
    }

    pub fn bind_addr(mut self, addr: SocketAddr) -> Self {
        self.config.bind_addr = addr;
        self
    }

    pub fn pool_config(mut self, config: PoolConfig) -> Self {
        self.config.pool = config;
        self
    }

    pub fn tls(mut self, cert_pem: String, key_pem: String) -> Self {
        self.config.tls = Some(TlsConfig {
            cert_pem,
            key_pem,
            client_ca_pem: None,
            alpn_protocols: vec![b"h2".to_vec(), b"http/1.1".to_vec()],
        });
        self
    }

    pub fn keep_alive(mut self, config: KeepAliveConfig) -> Self {
        self.config.keep_alive = config;
        self
    }

    pub fn fast_path(mut self, config: FastPathConfig) -> Self {
        self.config.fast_path = config;
        self
    }

    pub fn compression(mut self, config: CompressionConfig) -> Self {
        self.config.compression = config;
        self
    }

    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.config.request_timeout = timeout;
        self
    }

    pub fn max_body_size(mut self, size: usize) -> Self {
        self.config.max_body_size = size;
        self
    }

    pub fn http2(mut self, enabled: bool) -> Self {
        self.config.http2_enabled = enabled;
        self
    }

    pub fn http3(mut self, enabled: bool) -> Self {
        self.config.http3_enabled = enabled;
        self
    }

    pub fn shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.config.shutdown_timeout = timeout;
        self
    }

    pub fn build(self) -> Result<HttpServer> {
        let handler = self.handler.ok_or(HttpError::Internal("Handler required".into()))?;
        HttpServer::new(self.config, handler)
    }
}

/// Router for matching requests to handlers
pub struct Router {
    routes: Vec<Route>,
    fallback: Option<Arc<dyn RequestHandler>>,
}

struct Route {
    method: HttpMethod,
    path: String,
    handler: Arc<dyn RequestHandler>,
    params: Vec<String>,
}

impl Router {
    pub fn new() -> Self {
        Router {
            routes: Vec::new(),
            fallback: None,
        }
    }

    pub fn route(mut self, method: HttpMethod, path: &str, handler: Arc<dyn RequestHandler>) -> Self {
        self.routes.push(Route {
            method,
            path: path.to_string(),
            handler,
            params: extract_params(path),
        });
        self
    }

    pub fn get(mut self, path: &str, handler: Arc<dyn RequestHandler>) -> Self {
        self.route(HttpMethod::GET, path, handler)
    }

    pub fn post(mut self, path: &str, handler: Arc<dyn RequestHandler>) -> Self {
        self.route(HttpMethod::POST, path, handler)
    }

    pub fn put(mut self, path: &str, handler: Arc<dyn RequestHandler>) -> Self {
        self.route(HttpMethod::PUT, path, handler)
    }

    pub fn delete(mut self, path: &str, handler: Arc<dyn RequestHandler>) -> Self {
        self.route(HttpMethod::DELETE, path, handler)
    }

    pub fn fallback(mut self, handler: Arc<dyn RequestHandler>) -> Self {
        self.fallback = Some(handler);
        self
    }

    pub fn build(self) -> Arc<dyn RequestHandler> {
        Arc::new(self)
    }
}

impl RequestHandler for Router {
    fn handle(&self, request: ServerRequest) -> Result<ServerResponse> {
        for route in &self.routes {
            if route.method == request.method {
                if let Some(params) = match_route(&route.path, &request.path, &route.params) {
                    // In real impl, would add params to request
                    return route.handler.handle(request);
                }
            }
        }
        
        if let Some(fallback) = &self.fallback {
            fallback.handle(request)
        } else {
            Ok(ServerResponse {
                version: HttpVersion::Http11,
                status: 404,
                status_text: "Not Found".to_string(),
                headers: HeaderMap::new(),
                body: ZeroCopyBuffer::empty(),
                keep_alive: false,
            })
        }
    }
}

/// Extract parameter names from route pattern
fn extract_params(pattern: &str) -> Vec<String> {
    let mut params = Vec::new();
    for segment in pattern.split('/') {
        if segment.starts_with(':') {
            params.push(segment[1..].to_string());
        }
    }
    params
}

/// Match route pattern against path
fn match_route(pattern: &str, path: &str, param_names: &[String]) -> Option<Vec<String>> {
    let pattern_segments: Vec<&str> = pattern.split('/').collect();
    let path_segments: Vec<&str> = path.split('/').collect();
    
    if pattern_segments.len() != path_segments.len() {
        return None;
    }
    
    let mut params = Vec::new();
    for (p, s) in pattern_segments.iter().zip(path_segments.iter()) {
        if p.starts_with(':') {
            params.push(s.to_string());
        } else if *p != *s {
            return None;
        }
    }
    
    Some(params)
}

/// Simple handler for testing
pub struct SimpleHandler<F> {
    handler: F,
}

impl<F> SimpleHandler<F>
where
    F: Fn(ServerRequest) -> Result<ServerResponse> + Send + Sync,
{
    pub fn new(handler: F) -> Self {
        SimpleHandler { handler }
    }
}

impl<F> RequestHandler for SimpleHandler<F>
where
    F: Fn(ServerRequest) -> Result<ServerResponse> + Send + Sync,
{
    fn handle(&self, request: ServerRequest) -> Result<ServerResponse> {
        (self.handler)(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_server_config_default() {
        let config = ServerConfig::default();
        assert_eq!(config.bind_addr.port(), 8080);
        assert!(config.http2_enabled);
        assert!(!config.http3_enabled);
    }

    #[test]
    fn test_router() {
        let router = Router::new()
            .get("/hello", Arc::new(SimpleHandler::new(|req| {
                Ok(ServerResponse {
                    version: HttpVersion::Http11,
                    status: 200,
                    status_text: "OK".to_string(),
                    headers: HeaderMap::new(),
                    body: ZeroCopyBuffer::new(Bytes::from_static(b"Hello")),
                    keep_alive: true,
                })
            })))
            .get("/user/:id", Arc::new(SimpleHandler::new(|req| {
                Ok(ServerResponse {
                    version: HttpVersion::Http11,
                    status: 200,
                    status_text: "OK".to_string(),
                    headers: HeaderMap::new(),
                    body: ZeroCopyBuffer::new(Bytes::from_static(b"User")),
                    keep_alive: true,
                })
            })))
            .fallback(Arc::new(SimpleHandler::new(|_| {
                Ok(ServerResponse {
                    version: HttpVersion::Http11,
                    status: 404,
                    status_text: "Not Found".to_string(),
                    headers: HeaderMap::new(),
                    body: ZeroCopyBuffer::empty(),
                    keep_alive: false,
                })
            })))
            .build();

        let req = ServerRequest {
            method: HttpMethod::GET,
            path: "/hello".to_string(),
            version: HttpVersion::Http11,
            headers: HeaderMap::new(),
            body: ZeroCopyBuffer::empty(),
            remote_addr: "127.0.0.1:8080".parse().unwrap(),
            connection_id: 1,
            tls_resumed: false,
            http_version: HttpVersion::Http11,
        };

        let resp = router.handle(req).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body.as_bytes(), b"Hello");
    }

    #[test]
    fn test_route_matching() {
        assert!(match_route("/user/:id", "/user/123", &["id".to_string()]).is_some());
        assert!(match_route("/user/:id", "/user/abc", &["id".to_string()]).is_some());
        assert!(match_route("/api/:version/users/:id", "/api/v1/users/42", &["version".to_string(), "id".to_string()]).is_some());
        assert!(match_route("/user/:id", "/user", &["id".to_string()]).is_none());
        assert!(match_route("/user/:id", "/post/123", &["id".to_string()]).is_none());
    }
}