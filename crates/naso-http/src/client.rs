//! HTTP client with connection pooling and lifecycle management

use crate::error::{HttpError, Result};
use crate::connection::{Connection, ConnectionBuilder, ConnectionConfig, ConnectionState};
use crate::pool::{ConnectionPool, PoolConfig, PooledConnection, HostKey};
use crate::tls_session::{TlsSessionCache, TlsSessionManager};
use crate::compression::{CompressionMiddleware, CompressionConfig, CompressionAlgorithm};
use crate::{
    HeaderMap, HttpVersion, ZeroCopyBuffer, HttpMethod,
    ConnectionEvent, ConnectionStats,
};
use bytes::{Bytes, BytesMut};
use serde_json;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{debug, info, trace};

/// HTTP client configuration
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Connection pool configuration
    pub pool: PoolConfig,
    /// Default request timeout
    pub request_timeout: Duration,
    /// Default headers for all requests
    pub default_headers: HeaderMap,
    /// Proxy configuration
    pub proxy: Option<String>,
    /// Follow redirects
    pub follow_redirects: bool,
    /// Maximum redirects
    pub max_redirects: usize,
    /// Compression configuration
    pub compression: CompressionConfig,
    /// TLS session cache
    pub tls_session_cache: Option<Arc<TlsSessionCache>>,
    /// Enable HTTP/2
    pub http2_enabled: bool,
    /// Enable HTTP/3
    pub http3_enabled: bool,
    /// User agent string
    pub user_agent: String,
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            pool: PoolConfig::default(),
            request_timeout: Duration::from_secs(30),
            default_headers: HeaderMap::new(),
            proxy: None,
            follow_redirects: true,
            max_redirects: 10,
            compression: CompressionConfig::default(),
            tls_session_cache: None,
            http2_enabled: true,
            http3_enabled: false,
            user_agent: "naso-http/0.1".to_string(),
        }
    }
}

/// HTTP request
#[derive(Debug, Clone)]
pub struct Request {
    pub method: HttpMethod,
    pub url: String,
    pub version: HttpVersion,
    pub headers: HeaderMap,
    pub body: ZeroCopyBuffer,
    pub timeout: Option<Duration>,
    pub follow_redirects: bool,
}

impl Request {
    /// Create new GET request
    pub fn get(url: &str) -> Self {
        Request::new(HttpMethod::GET, url)
    }

    /// Create new POST request
    pub fn post(url: &str) -> Self {
        Request::new(HttpMethod::POST, url)
    }

    /// Create new PUT request
    pub fn put(url: &str) -> Self {
        Request::new(HttpMethod::PUT, url)
    }

    /// Create new DELETE request
    pub fn delete(url: &str) -> Self {
        Request::new(HttpMethod::DELETE, url)
    }

    /// Create new request
    pub fn new(method: HttpMethod, url: &str) -> Self {
        Request {
            method,
            url: url.to_string(),
            version: HttpVersion::Http11,
            headers: HeaderMap::new(),
            body: ZeroCopyBuffer::empty(),
            timeout: None,
            follow_redirects: true,
        }
    }

    /// Set header
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.insert(Bytes::copy_from_slice(name.as_bytes()), Bytes::copy_from_slice(value.as_bytes()));
        self
    }

    /// Set multiple headers
    pub fn headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }

    /// Set request body
    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = ZeroCopyBuffer::new(body.into());
        self
    }

    /// Set JSON body
    pub fn json(mut self, json: &str) -> Self {
        self.headers.insert(
            Bytes::from_static(b"Content-Type"),
            Bytes::from_static(b"application/json"),
        );
        self.body = ZeroCopyBuffer::new(Bytes::copy_from_slice(json.as_bytes()));
        self
    }

    /// Set form body
    pub fn form(mut self, form: &str) -> Self {
        self.headers.insert(
            Bytes::from_static(b"Content-Type"),
            Bytes::from_static(b"application/x-www-form-urlencoded"),
        );
        self.body = ZeroCopyBuffer::new(Bytes::copy_from_slice(form.as_bytes()));
        self
    }

    /// Set timeout
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Set HTTP version
    pub fn version(mut self, version: HttpVersion) -> Self {
        self.version = version;
        self
    }

    /// Disable redirect following
    pub fn no_redirects(mut self) -> Self {
        self.follow_redirects = false;
        self
    }
}

/// HTTP response
#[derive(Debug, Clone)]
pub struct Response {
    pub version: HttpVersion,
    pub status: u16,
    pub status_text: String,
    pub headers: HeaderMap,
    pub body: ZeroCopyBuffer,
    pub connection_reused: bool,
    pub tls_resumed: bool,
    pub compression: Option<CompressionAlgorithm>,
    pub timing: ResponseTiming,
}

/// Response timing information
#[derive(Debug, Default, Clone)]
pub struct ResponseTiming {
    pub dns_lookup_ms: f64,
    pub tcp_connect_ms: f64,
    pub tls_handshake_ms: f64,
    pub request_sent_ms: f64,
    pub response_start_ms: f64,
    pub response_complete_ms: f64,
    pub total_ms: f64,
}

impl Response {
    /// Check if response is successful (2xx)
    pub fn is_success(&self) -> bool {
        self.status >= 200 && self.status < 300
    }

    /// Check if response is redirect (3xx)
    pub fn is_redirect(&self) -> bool {
        self.status >= 300 && self.status < 400
    }

    /// Check if response is client error (4xx)
    pub fn is_client_error(&self) -> bool {
        self.status >= 400 && self.status < 500
    }

    /// Check if response is server error (5xx)
    pub fn is_server_error(&self) -> bool {
        self.status >= 500
    }

    /// Get header value
    pub fn header(&self, name: &str) -> Option<&[u8]> {
        self.headers.get(name.as_bytes())
    }

    /// Get body as bytes
    pub fn body(&self) -> &[u8] {
        self.body.as_bytes()
    }

    /// Get body as string
    pub fn text(&self) -> Result<String> {
        String::from_utf8(self.body.as_bytes().to_vec())
            .map_err(|_| HttpError::InvalidUtf8)
    }

    /// Parse body as JSON
    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(self.body.as_bytes())
            .map_err(|_| HttpError::InvalidJson)
    }
}

/// HTTP client with connection pooling
pub struct HttpClient {
    config: ClientConfig,
    pool: Arc<ConnectionPool>,
    tls_manager: Option<TlsSessionManager>,
    compression: Mutex<CompressionMiddleware>,
    default_headers: HeaderMap,
}

impl HttpClient {
    /// Create new HTTP client
    pub fn new(config: ClientConfig) -> Result<Self> {
        let pool = Arc::new(ConnectionPool::new(config.pool.clone()));
        pool.start_maintenance();

        let tls_manager = config.tls_session_cache.as_ref().map(|cache| {
            let mut manager = TlsSessionManager::new(cache.clone());
            // Would set client config here
            manager
        });

        let compression = Mutex::new(CompressionMiddleware::new(config.compression.clone()));

        Ok(HttpClient {
            default_headers: config.default_headers.clone(),
            config,
            pool,
            tls_manager,
            compression,
        })
    }

    /// Create client with default configuration
    pub fn builder() -> ClientBuilder {
        ClientBuilder::new()
    }

    /// Execute request
    pub async fn request(&self, mut request: Request) -> Result<Response> {
        // Apply default headers
        for (name, value) in self.default_headers.iter() {
            if request.headers.get(name).is_none() {
                request.headers.insert(Bytes::copy_from_slice(name), Bytes::copy_from_slice(value));
            }
        }

        // Set User-Agent if not present
        if request.headers.get(b"user-agent").is_none() {
            request.headers.insert(
                Bytes::from_static(b"User-Agent"),
                Bytes::from(self.config.user_agent.clone()),
            );
        }

        // Set Host header from URL
        let host_key = self.extract_host_key(&request.url)?;
        
        // Get connection from pool
        let mut pooled_conn = self.pool.get_connection(host_key.clone()).await?;
        
        // Determine protocol
        let (response, connection_stats) = self.execute_on_connection(&mut pooled_conn, &mut request, &host_key).await?;
        
        // Return connection to pool
        drop(pooled_conn);

        Ok(response)
    }

    /// Execute request on a specific connection
    async fn execute_on_connection(
        &self,
        pooled_conn: &mut PooledConnection,
        request: &mut Request,
        host_key: &HostKey,
    ) -> Result<(Response, ConnectionStats)> {
        let conn = pooled_conn.connection_mut();
        
        // Build request
        let request_bytes = self.build_request(request, host_key)?;
        
        // Send request based on HTTP version
        let response_bytes = match conn.http_version() {
            HttpVersion::Http11 | HttpVersion::Http10 => {
                self.send_http1(request_bytes, conn).await?
            }
            #[cfg(feature = "http2")]
            HttpVersion::Http2 => {
                self.send_http2(request_bytes, conn).await?
            }
            #[cfg(feature = "http3")]
            HttpVersion::Http3 => {
                self.send_http3(request_bytes, conn).await?
            }
            #[cfg(not(any(feature = "http2", feature = "http3")))]
            _ => return Err(HttpError::NotImplemented("HTTP/2 and HTTP/3 not enabled".into())),
        };

        // Parse response
        let response = self.parse_response(response_bytes, conn).await?;
        
        Ok((response, conn.stats()))
    }

    /// Build HTTP/1.1 request
    fn build_request(&self, request: &Request, host_key: &HostKey) -> Result<Bytes> {
        let mut buf = BytesMut::new();
        
        // Request line
        buf.extend_from_slice(request.method.as_str().as_bytes());
        buf.extend_from_slice(b" ");
        
        // Extract path from URL
        let path = self.extract_path(&request.url);
        buf.extend_from_slice(path.as_bytes());
        
        buf.extend_from_slice(b" HTTP/1.1\r\n");
        
        // Host header
        buf.extend_from_slice(b"Host: ");
        buf.extend_from_slice(host_key.host.as_bytes());
        if host_key.port != 80 && host_key.port != 443 {
            buf.extend_from_slice(b":");
            buf.extend_from_slice(host_key.port.to_string().as_bytes());
        }
        buf.extend_from_slice(b"\r\n");
        
        // Headers
        for (name, value) in request.headers.iter() {
            buf.extend_from_slice(name);
            buf.extend_from_slice(b": ");
            buf.extend_from_slice(value);
            buf.extend_from_slice(b"\r\n");
        }
        
        // Connection
        buf.extend_from_slice(b"Connection: keep-alive\r\n");
        
        // Accept-Encoding
        buf.extend_from_slice(b"Accept-Encoding: gzip, deflate, br, zstd\r\n");
        
        // User-Agent
        if request.headers.get(b"user-agent").is_none() {
            buf.extend_from_slice(b"User-Agent: ");
            buf.extend_from_slice(self.config.user_agent.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }
        
        // Content-Length
        if !request.body.is_empty() {
            buf.extend_from_slice(format!("Content-Length: {}\r\n", request.body.len()).as_bytes());
        }
        
        buf.extend_from_slice(b"\r\n");
        
        // Body
        if !request.body.is_empty() {
            buf.extend_from_slice(request.body.as_bytes());
        }
        
        Ok(buf.freeze())
    }

    /// Send HTTP/1.1 request
    async fn send_http1(&self, request: Bytes, conn: &mut Connection) -> Result<Bytes> {
        // In real implementation, would write to socket and read response
        // This is a placeholder
        conn.record_bytes_sent(request.len() as u64);
        
        // Mock response
        Ok(Bytes::from_static(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nHello"))
    }

    /// Send HTTP/2 request
    #[cfg(feature = "http2")]
    async fn send_http2(&self, _request: Bytes, _conn: &mut Connection) -> Result<Bytes> {
        // Would use h2 crate
        Err(HttpError::NotImplemented("HTTP/2 client not fully implemented".into()))
    }

    /// Send HTTP/3 request
    #[cfg(feature = "http3")]
    async fn send_http3(&self, _request: Bytes, _conn: &mut Connection) -> Result<Bytes> {
        // Would use quinn/h3 crate
        Err(HttpError::NotImplemented("HTTP/3 client not fully implemented".into()))
    }

    /// Parse HTTP response
    async fn parse_response(&self, data: Bytes, conn: &mut Connection) -> Result<Response> {
        // Simplified parsing
        let data_str = std::str::from_utf8(&data).unwrap_or("");
        
        let mut lines = data_str.lines();
        let status_line = lines.next().unwrap_or("HTTP/1.1 200 OK");
        let parts: Vec<&str> = status_line.splitn(3, ' ').collect();
        
        let version = if parts[0].contains("2.0") { HttpVersion::Http2 }
            else if parts[0].contains("3.0") { HttpVersion::Http3 }
            else { HttpVersion::Http11 };
        
        let status = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(200);
        let status_text = parts.get(2).copied().unwrap_or("OK").to_string();
        
        let mut headers = HeaderMap::new();
        for line in lines {
            if line.is_empty() { break; }
            if let Some(colon) = line.find(':') {
                let name = line[..colon].trim();
                let value = line[colon+1..].trim();
                headers.insert(Bytes::copy_from_slice(name.as_bytes()), Bytes::copy_from_slice(value.as_bytes()));
            }
        }
        
        // Find body
        let body_start = data_str.find("\r\n\r\n").map(|i| i + 4).unwrap_or(data.len());
        let body = if body_start < data.len() {
            ZeroCopyBuffer::new(data.slice(body_start..))
        } else {
            ZeroCopyBuffer::empty()
        };
        
        // Handle compression
        let compression = if let Some(encoding) = headers.get(b"content-encoding") {
            CompressionAlgorithm::from_encoding(std::str::from_utf8(encoding).unwrap_or(""))
        } else {
            None
        };
        
        let mut response = Response {
            version,
            status,
            status_text,
            headers,
            body,
            connection_reused: conn.is_reused(),
            tls_resumed: false,
            compression,
            timing: ResponseTiming::default(),
        };
        
        // Decompress if needed
        if let Some(algo) = response.compression {
            let mut compression = self.compression.lock().await;
            compression.process_response("", "", response.body.as_bytes_mut()).ok();
        }
        
        Ok(response)
    }

    /// Extract host key from URL
    fn extract_host_key(&self, url: &str) -> Result<HostKey> {
        HostKey::from_url(url)
    }

    /// Extract path from URL
    fn extract_path(&self, url: &str) -> String {
        let url = url.trim_start_matches("http://").trim_start_matches("https://");
        if let Some(path_start) = url.find('/') {
            url[path_start..].to_string()
        } else {
            "/".to_string()
        }
    }

    /// Convenience methods
    pub async fn get(&self, url: &str) -> Result<Response> {
        self.request(Request::get(url)).await
    }

    pub async fn post(&self, url: &str, body: impl Into<Bytes>) -> Result<Response> {
        self.request(Request::post(url).body(body)).await
    }

    pub async fn put(&self, url: &str, body: impl Into<Bytes>) -> Result<Response> {
        self.request(Request::put(url).body(body)).await
    }

    pub async fn delete(&self, url: &str) -> Result<Response> {
        self.request(Request::delete(url)).await
    }

    /// Get connection pool
    pub fn pool(&self) -> &ConnectionPool {
        &self.pool
    }

    /// Get client configuration
    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// Close all connections
    pub async fn close(&self) {
        self.pool.clear().await;
    }
}

/// Client builder
pub struct ClientBuilder {
    config: ClientConfig,
}

impl ClientBuilder {
    pub fn new() -> Self {
        ClientBuilder {
            config: ClientConfig::default(),
        }
    }

    pub fn pool_config(mut self, config: PoolConfig) -> Self {
        self.config.pool = config;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.request_timeout = timeout;
        self
    }

    pub fn default_header(mut self, name: &str, value: &str) -> Self {
        self.config.default_headers.insert(Bytes::copy_from_slice(name.as_bytes()), Bytes::copy_from_slice(value.as_bytes()));
        self
    }

    pub fn proxy(mut self, proxy: &str) -> Self {
        self.config.proxy = Some(proxy.to_string());
        self
    }

    pub fn follow_redirects(mut self, follow: bool) -> Self {
        self.config.follow_redirects = follow;
        self
    }

    pub fn max_redirects(mut self, max: usize) -> Self {
        self.config.max_redirects = max;
        self
    }

    pub fn compression(mut self, config: CompressionConfig) -> Self {
        self.config.compression = config;
        self
    }

    pub fn tls_session_cache(mut self, cache: Arc<TlsSessionCache>) -> Self {
        self.config.tls_session_cache = Some(cache);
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

    pub fn user_agent(mut self, ua: &str) -> Self {
        self.config.user_agent = ua.to_string();
        self
    }

    pub fn build(self) -> Result<HttpClient> {
        HttpClient::new(self.config)
    }
}

impl Default for ClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_request_builder() {
        let req = Request::get("http://example.com/path")
            .header("X-Custom", "value")
            .timeout(Duration::from_secs(10));
        
        assert_eq!(req.method, HttpMethod::GET);
        assert_eq!(req.url, "http://example.com/path");
        assert_eq!(req.headers.get(b"x-custom"), Some(&b"value"[..]));
        assert_eq!(req.timeout, Some(Duration::from_secs(10)));
    }

    #[test]
    fn test_response_checks() {
        let mut headers = HeaderMap::new();
        let response = Response {
            version: HttpVersion::Http11,
            status: 200,
            status_text: "OK".to_string(),
            headers,
            body: ZeroCopyBuffer::new(Bytes::from_static(b"hello")),
            connection_reused: false,
            tls_resumed: false,
            compression: None,
            timing: ResponseTiming::default(),
        };
        
        assert!(response.is_success());
        assert!(!response.is_redirect());
        assert!(!response.is_client_error());
        assert!(!response.is_server_error());
    }

    #[test]
    fn test_client_builder() {
        let client = HttpClient::builder()
            .timeout(Duration::from_secs(60))
            .user_agent("test-client")
            .build();
        
        assert!(client.is_ok());
    }
}