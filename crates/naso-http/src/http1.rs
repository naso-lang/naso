//! HTTP/1.1 connection with keep-alive and pipelining support

use crate::error::{HttpError, Result};
use crate::connection::{Connection, ConnectionConfig, ConnectionState};
use crate::{HeaderMap, HttpVersion, ZeroCopyBuffer, ConnectionEvent};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use httparse::{Header, Response as HttpParseResponse, Request as HttpParseRequest, EMPTY_HEADER};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;
use tracing::{debug, trace, warn};

/// HTTP/1.1 connection with pipelining support
pub struct Http1Connection {
    pub connection: Connection,
    stream: Option<TcpStream>,
    read_buffer: BytesMut,
    write_buffer: BytesMut,
    /// Pipeline of pending requests
    request_pipeline: Vec<PendingRequest>,
    /// Current request being processed
    current_request: Option<Http1Request>,
    /// Current response being sent
    current_response: Option<Http1Response>,
    /// Parser state
    parser_state: ParserState,
    /// Keep-alive configuration
    keep_alive: KeepAliveConfig,
}

/// Pending request in pipeline
#[derive(Debug)]
struct PendingRequest {
    request: Http1Request,
    response_tx: Option<tokio::sync::oneshot::Sender<Result<Http1Response>>>,
}

/// HTTP/1.1 request
#[derive(Debug, Clone)]
pub struct Http1Request {
    pub method: String,
    pub path: String,
    pub version: HttpVersion,
    pub headers: HeaderMap,
    pub body: ZeroCopyBuffer,
    pub keep_alive: bool,
    pub content_length: Option<u64>,
    pub chunked: bool,
}

/// HTTP/1.1 response
#[derive(Debug, Clone)]
pub struct Http1Response {
    pub version: HttpVersion,
    pub status: u16,
    pub reason: String,
    pub headers: HeaderMap,
    pub body: ZeroCopyBuffer,
    pub keep_alive: bool,
    pub content_length: Option<u64>,
    pub chunked: bool,
}

/// Parser state for incremental parsing
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserState {
    /// Parsing request line
    RequestLine,
    /// Parsing headers
    Headers,
    /// Parsing body (content-length)
    BodyContentLength { remaining: u64 },
    /// Parsing chunked body
    BodyChunked { chunk_size: u64, in_chunk: bool },
    /// Complete message
    Complete,
    /// Error state
    Error,
}

/// Keep-alive configuration
#[derive(Debug, Clone)]
pub struct KeepAliveConfig {
    pub enabled: bool,
    pub timeout: Duration,
    pub max_requests: u32,
    pub request_count: u32,
}

impl Default for KeepAliveConfig {
    fn default() -> Self {
        KeepAliveConfig {
            enabled: true,
            timeout: Duration::from_millis(crate::DEFAULT_KEEP_ALIVE_TIMEOUT_MS),
            max_requests: crate::DEFAULT_MAX_REQUESTS_PER_CONNECTION,
            request_count: 0,
        }
    }
}

/// HTTP/1.1 codec for encoding/decoding
pub struct Http1Codec;

impl Http1Codec {
    /// Encode request to bytes
    pub fn encode_request(req: &Http1Request, buf: &mut BytesMut) {
        // Request line
        buf.put_slice(req.method.as_bytes());
        buf.put_slice(b" ");
        buf.put_slice(req.path.as_bytes());
        buf.put_slice(b" ");
        match req.version {
            HttpVersion::Http10 => buf.put_slice(b"HTTP/1.0"),
            HttpVersion::Http11 => buf.put_slice(b"HTTP/1.1"),
            _ => buf.put_slice(b"HTTP/1.1"),
        }
        buf.put_slice(b"\r\n");

        // Host header (required for HTTP/1.1)
        if req.headers.get(b"host").is_none() {
            // Extract host from path or use default
            buf.put_slice(b"Host: localhost\r\n");
        }

        // Headers
        for (name, value) in req.headers.iter() {
            buf.put_slice(name);
            buf.put_slice(b": ");
            buf.put_slice(value);
            buf.put_slice(b"\r\n");
        }

        // Connection header
        if req.keep_alive {
            buf.put_slice(b"Connection: keep-alive\r\n");
        } else {
            buf.put_slice(b"Connection: close\r\n");
        }

        // Content-Length or Transfer-Encoding
        if req.chunked {
            buf.put_slice(b"Transfer-Encoding: chunked\r\n");
        } else if let Some(len) = req.content_length {
            buf.put_slice(format!("Content-Length: {}\r\n", len).as_bytes());
        } else if !req.body.is_empty() {
            buf.put_slice(format!("Content-Length: {}\r\n", req.body.len()).as_bytes());
        }

        buf.put_slice(b"\r\n");

        // Body
        if req.chunked {
            Self::encode_chunked_body(&req.body, buf);
        } else if !req.body.is_empty() {
            buf.put_slice(req.body.as_bytes());
        }
    }

    /// Encode response to bytes
    pub fn encode_response(resp: &Http1Response, buf: &mut BytesMut) {
        // Status line
        match resp.version {
            HttpVersion::Http10 => buf.put_slice(b"HTTP/1.0 "),
            HttpVersion::Http11 => buf.put_slice(b"HTTP/1.1 "),
            _ => buf.put_slice(b"HTTP/1.1 "),
        }
        buf.put_slice(resp.status.to_string().as_bytes());
        buf.put_slice(b" ");
        buf.put_slice(resp.reason.as_bytes());
        buf.put_slice(b"\r\n");

        // Headers
        for (name, value) in resp.headers.iter() {
            buf.put_slice(name);
            buf.put_slice(b": ");
            buf.put_slice(value);
            buf.put_slice(b"\r\n");
        }

        // Connection header
        if resp.keep_alive {
            buf.put_slice(b"Connection: keep-alive\r\n");
        } else {
            buf.put_slice(b"Connection: close\r\n");
        }

        // Content-Length or Transfer-Encoding
        if resp.chunked {
            buf.put_slice(b"Transfer-Encoding: chunked\r\n");
        } else if let Some(len) = resp.content_length {
            buf.put_slice(format!("Content-Length: {}\r\n", len).as_bytes());
        } else if !resp.body.is_empty() {
            buf.put_slice(format!("Content-Length: {}\r\n", resp.body.len()).as_bytes());
        }

        buf.put_slice(b"\r\n");

        // Body
        if resp.chunked {
            Self::encode_chunked_body(&resp.body, buf);
        } else if !resp.body.is_empty() {
            buf.put_slice(resp.body.as_bytes());
        }
    }

    /// Encode body in chunked format
    fn encode_chunked_body(body: &ZeroCopyBuffer, buf: &mut BytesMut) {
        let data = body.as_bytes();
        if !data.is_empty() {
            buf.put_slice(format!("{:x}\r\n", data.len()).as_bytes());
            buf.put_slice(data);
            buf.put_slice(b"\r\n");
        }
        // Final chunk
        buf.put_slice(b"0\r\n\r\n");
    }

    /// Decode chunked body
    pub fn decode_chunked_body(data: &mut BytesMut) -> Result<ZeroCopyBuffer> {
        let mut result = BytesMut::new();
        let mut pos = 0;

        while pos < data.len() {
            // Find chunk size line
            let line_end = data[pos..].windows(2).position(|w| w == b"\r\n");
            let line_end = match line_end {
                Some(end) => pos + end,
                None => return Err(HttpError::Protocol("Incomplete chunk size line".into())),
            };

            // Parse chunk size
            let chunk_line = &data[pos..line_end];
            let chunk_size = Self::parse_hex(chunk_line)
                .ok_or_else(|| HttpError::Protocol("Invalid chunk size".into()))?;

            pos = line_end + 2; // Skip \r\n

            if chunk_size == 0 {
                // Final chunk - skip trailing \r\n
                if data.len() >= pos + 2 && &data[pos..pos+2] == b"\r\n" {
                    pos += 2;
                }
                break;
            }

            // Check if we have enough data
            let chunk_size_usize = chunk_size as usize;
            if data.len() < pos + chunk_size_usize + 2 {
                return Err(HttpError::Protocol("Incomplete chunk data".into()));
            }

            // Copy chunk data
            result.extend_from_slice(&data[pos..pos + chunk_size_usize]);
            pos += chunk_size_usize + 2; // Skip data + \r\n
        }

        // Remove consumed data
        data.advance(pos);

        Ok(ZeroCopyBuffer::new(result.freeze()))
    }

    /// Parse hex string
    fn parse_hex(s: &[u8]) -> Option<u64> {
        let mut result = 0u64;
        for &b in s {
            let digit = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return None,
            };
            result = result.checked_mul(16)?.checked_add(digit as u64)?;
        }
        Some(result)
    }
}

impl Http1Connection {
    /// Create new HTTP/1.1 connection
    pub fn new(connection: Connection, stream: TcpStream) -> Self {
        let keep_alive = KeepAliveConfig {
            enabled: true,
            timeout: connection.config().keep_alive_timeout,
            max_requests: connection.config().max_requests,
            request_count: 0,
        };

        Http1Connection {
            connection,
            stream: Some(stream),
            read_buffer: BytesMut::with_capacity(8192),
            write_buffer: BytesMut::with_capacity(8192),
            request_pipeline: Vec::new(),
            current_request: None,
            current_response: None,
            parser_state: ParserState::RequestLine,
            keep_alive,
        }
    }

    /// Get reference to underlying connection
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Get mutable reference to underlying connection
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }

    /// Check if connection is alive
    pub fn is_alive(&self) -> bool {
        self.connection.state().is_active() && self.stream.is_some()
    }

    /// Read data from stream into buffer
    pub fn fill_read_buffer(&mut self) -> Result<usize> {
        let stream = self.stream.as_mut().ok_or(HttpError::ConnectionClosed)?;
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).map_err(|e| HttpError::Io(e.to_string()))?;
        if n == 0 {
            return Err(HttpError::ConnectionClosed);
        }
        self.read_buffer.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    /// Flush write buffer to stream
    pub fn flush_write_buffer(&mut self) -> Result<()> {
        let stream = self.stream.as_mut().ok_or(HttpError::ConnectionClosed)?;
        while !self.write_buffer.is_empty() {
            let n = stream.write(&self.write_buffer).map_err(|e| HttpError::Io(e.to_string()))?;
            if n == 0 {
                return Err(HttpError::ConnectionClosed);
            }
            self.write_buffer.advance(n);
        }
        stream.flush().map_err(|e| HttpError::Io(e.to_string()))?;
        Ok(())
    }

    /// Parse incoming request (for server)
    pub fn parse_request(&mut self) -> Result<Option<Http1Request>> {
        loop {
            match self.parser_state {
                ParserState::RequestLine | ParserState::Headers => {
                    if self.read_buffer.len() < 2 {
                        return Ok(None); // Need more data
                    }

                    // Use httparse for robust parsing
                    let mut headers = [EMPTY_HEADER; 64];
                    let mut req = HttpParseRequest::new(&mut headers);
                    
                    match req.parse(&self.read_buffer) {
                        Ok(httparse::Status::Complete(len)) => {
                            let method = req.method.unwrap_or("GET").to_string();
                            let path = req.path.unwrap_or("/").to_string();
                            let version = match req.version {
                                Some(1) => HttpVersion::Http11,
                                Some(0) => HttpVersion::Http10,
                                _ => HttpVersion::Http11,
                            };

                            let mut header_map = HeaderMap::new();
                            let mut keep_alive = true;
                            let mut content_length = None;
                            let mut chunked = false;

                            for header in req.headers.iter() {
                                if header.name.is_empty() { break; }
                                header_map.insert(
                                    Bytes::copy_from_slice(header.name.as_bytes()),
                                    Bytes::copy_from_slice(header.value),
                                );

                                // Check Connection header
                                if header.name.eq_ignore_ascii_case("connection") {
                                    let val = std::str::from_utf8(header.value).unwrap_or("");
                                    if val.eq_ignore_ascii_case("close") {
                                        keep_alive = false;
                                    }
                                }
                                // Check Content-Length
                                if header.name.eq_ignore_ascii_case("content-length") {
                                    if let Ok(len) = std::str::from_utf8(header.value).unwrap_or("").parse() {
                                        content_length = Some(len);
                                    }
                                }
                                // Check Transfer-Encoding
                                if header.name.eq_ignore_ascii_case("transfer-encoding") {
                                    let val = std::str::from_utf8(header.value).unwrap_or("");
                                    if val.contains("chunked") {
                                        chunked = true;
                                    }
                                }
                            }

                            // Consume parsed data
                            self.read_buffer.advance(len);

                            // Set parser state for body
                            if chunked {
                                self.parser_state = ParserState::BodyChunked { chunk_size: 0, in_chunk: false };
                            } else if let Some(len) = content_length {
                                if len > 0 {
                                    self.parser_state = ParserState::BodyContentLength { remaining: len };
                                } else {
                                    self.parser_state = ParserState::Complete;
                                }
                            } else {
                                self.parser_state = ParserState::Complete;
                            }

                            let request = Http1Request {
                                method,
                                path,
                                version,
                                headers: header_map,
                                body: ZeroCopyBuffer::empty(),
                                keep_alive: keep_alive && self.keep_alive.enabled,
                                content_length,
                                chunked,
                            };

                            self.current_request = Some(request.clone());
                            return Ok(Some(request));
                        }
                        Ok(httparse::Status::Partial) => {
                            return Ok(None); // Need more data
                        }
                        Err(e) => {
                            self.parser_state = ParserState::Error;
                            return Err(HttpError::Protocol(format!("Parse error: {}", e)));
                        }
                    }
                }
                ParserState::BodyContentLength { remaining } => {
                    let available = self.read_buffer.len().min(remaining as usize);
                    if available > 0 {
                        if self.current_request.is_some() {
                            // Append to body (simplified - in real impl would be streaming)
                        }
                        self.read_buffer.advance(available);
                        // Update remaining
                        if available >= remaining as usize {
                            self.parser_state = ParserState::Complete;
                        } else {
                            self.parser_state = ParserState::BodyContentLength { 
                                remaining: remaining - available as u64 
                            };
                        }
                    } else {
                        return Ok(None); // Need more data
                    }
                }
                ParserState::BodyChunked { chunk_size, in_chunk } => {
                    // Use codec to decode chunked body
                    if let Ok(body) = Http1Codec::decode_chunked_body(&mut self.read_buffer) {
                        if self.current_request.is_some() {
                            // Set body
                        }
                        self.parser_state = ParserState::Complete;
                    } else {
                        return Ok(None); // Need more data
                    }
                }
                ParserState::Complete => {
                    self.parser_state = ParserState::RequestLine;
                    if let Some(req) = self.current_request.take() {
                        return Ok(Some(req));
                    }
                }
                ParserState::Error => {
                    return Err(HttpError::Protocol("Parser in error state".into()));
                }
            }
        }
    }

    /// Parse incoming response (for client)
    pub fn parse_response(&mut self) -> Result<Option<Http1Response>> {
        loop {
            match self.parser_state {
                ParserState::RequestLine | ParserState::Headers => {
                    if self.read_buffer.len() < 2 {
                        return Ok(None);
                    }

                    let mut headers = [EMPTY_HEADER; 64];
                    let mut resp = HttpParseResponse::new(&mut headers);
                    
                    match resp.parse(&self.read_buffer) {
                        Ok(httparse::Status::Complete(len)) => {
                            let status = resp.code.unwrap_or(200) as u16;
                            let version = match resp.version {
                                Some(1) => HttpVersion::Http11,
                                Some(0) => HttpVersion::Http10,
                                _ => HttpVersion::Http11,
                            };

                            let reason = std::str::from_utf8(
                                &self.read_buffer[len..].iter().take_while(|&&b| b != b'\r').cloned().collect::<Vec<_>>()
                            ).unwrap_or("OK").to_string();

                            let mut header_map = HeaderMap::new();
                            let mut keep_alive = true;
                            let mut content_length = None;
                            let mut chunked = false;

                            for header in resp.headers.iter() {
                                if header.name.is_empty() { break; }
                                header_map.insert(
                                    Bytes::copy_from_slice(header.name.as_bytes()),
                                    Bytes::copy_from_slice(header.value),
                                );

                                if header.name.eq_ignore_ascii_case("connection") {
                                    let val = std::str::from_utf8(header.value).unwrap_or("");
                                    if val.eq_ignore_ascii_case("close") {
                                        keep_alive = false;
                                    }
                                }
                                if header.name.eq_ignore_ascii_case("content-length") {
                                    if let Ok(len) = std::str::from_utf8(header.value).unwrap_or("").parse() {
                                        content_length = Some(len);
                                    }
                                }
                                if header.name.eq_ignore_ascii_case("transfer-encoding") {
                                    let val = std::str::from_utf8(header.value).unwrap_or("");
                                    if val.contains("chunked") {
                                        chunked = true;
                                    }
                                }
                            }

                            self.read_buffer.advance(len);

                            if chunked {
                                self.parser_state = ParserState::BodyChunked { chunk_size: 0, in_chunk: false };
                            } else if let Some(len) = content_length {
                                if len > 0 {
                                    self.parser_state = ParserState::BodyContentLength { remaining: len };
                                } else {
                                    self.parser_state = ParserState::Complete;
                                }
                            } else {
                                self.parser_state = ParserState::Complete;
                            }

                            let response = Http1Response {
                                version,
                                status,
                                reason,
                                headers: header_map,
                                body: ZeroCopyBuffer::empty(),
                                keep_alive: keep_alive && self.keep_alive.enabled,
                                content_length,
                                chunked,
                            };

                            self.current_response = Some(response.clone());
                            return Ok(Some(response));
                        }
                        Ok(httparse::Status::Partial) => return Ok(None),
                        Err(e) => {
                            self.parser_state = ParserState::Error;
                            return Err(HttpError::Protocol(format!("Parse error: {}", e)));
                        }
                    }
                }
                ParserState::BodyContentLength { remaining } => {
                    let available = self.read_buffer.len().min(remaining as usize);
                    if available > 0 {
                        self.read_buffer.advance(available);
                        if available >= remaining as usize {
                            self.parser_state = ParserState::Complete;
                        } else {
                            self.parser_state = ParserState::BodyContentLength { 
                                remaining: remaining - available as u64 
                            };
                        }
                    } else {
                        return Ok(None);
                    }
                }
                ParserState::BodyChunked { .. } => {
                    if let Ok(_body) = Http1Codec::decode_chunked_body(&mut self.read_buffer) {
                        self.parser_state = ParserState::Complete;
                    } else {
                        return Ok(None);
                    }
                }
                ParserState::Complete => {
                    self.parser_state = ParserState::RequestLine;
                    if let Some(resp) = self.current_response.take() {
                        return Ok(Some(resp));
                    }
                }
                ParserState::Error => {
                    return Err(HttpError::Protocol("Parser in error state".into()));
                }
            }
        }
    }

    /// Send request (client)
    pub fn send_request(&mut self, request: Http1Request) -> Result<()> {
        Http1Codec::encode_request(&request, &mut self.write_buffer);
        self.flush_write_buffer()?;
        
        self.connection.increment_request_count();
        self.keep_alive.request_count += 1;
        self.connection.set_state(ConnectionState::Sending);
        
        Ok(())
    }

    /// Send response (server)
    pub fn send_response(&mut self, response: Http1Response) -> Result<()> {
        Http1Codec::encode_response(&response, &mut self.write_buffer);
        self.flush_write_buffer()?;
        
        self.connection.record_bytes_sent(self.write_buffer.len() as u64);
        self.connection.set_state(ConnectionState::Idle);
        
        // Check keep-alive
        if !response.keep_alive || self.keep_alive.request_count >= self.keep_alive.max_requests {
            self.connection.set_state(ConnectionState::Closing);
        }
        
        Ok(())
    }

    /// Pipeline a request (send without waiting for response)
    pub fn pipeline_request(&mut self, request: Http1Request) -> Result<()> {
        if !self.keep_alive.enabled {
            return Err(HttpError::Protocol("Pipelining requires keep-alive".into()));
        }
        if self.keep_alive.request_count >= self.keep_alive.max_requests {
            return Err(HttpError::MaxRequestsExceeded);
        }

        Http1Codec::encode_request(&request, &mut self.write_buffer);
        self.flush_write_buffer()?;
        
        self.keep_alive.request_count += 1;
        Ok(())
    }

    /// Check if we should keep connection alive
    pub fn should_keep_alive(&self) -> bool {
        self.keep_alive.enabled 
            && self.keep_alive.request_count < self.keep_alive.max_requests
            && self.connection.state() != ConnectionState::Closing
            && self.connection.state() != ConnectionState::Closed
    }

    /// Reset for next request (keep-alive)
    pub fn reset_for_next_request(&mut self) {
        self.parser_state = ParserState::RequestLine;
        self.current_request = None;
        self.current_response = None;
        self.connection.set_state(ConnectionState::Idle);
    }

    /// Shutdown connection
    pub fn shutdown(&mut self) -> Result<()> {
        if let Some(mut stream) = self.stream.take() {
            stream.shutdown(std::net::Shutdown::Both).ok();
        }
        self.connection.close();
        Ok(())
    }
}

/// Fast path for common request/response patterns
pub struct FastPathHandler {
    /// Pre-allocated buffers for common sizes
    small_buffer: BytesMut,
    medium_buffer: BytesMut,
    large_buffer: BytesMut,
}

impl FastPathHandler {
    pub fn new() -> Self {
        FastPathHandler {
            small_buffer: BytesMut::with_capacity(1024),
            medium_buffer: BytesMut::with_capacity(8192),
            large_buffer: BytesMut::with_capacity(65536),
        }
    }

    /// Handle simple GET request (fast path)
    pub fn handle_get(&mut self, path: &str, headers: &HeaderMap) -> BytesMut {
        let buf = if path.len() < 100 { &mut self.small_buffer } else { &mut self.medium_buffer };
        buf.clear();
        
        buf.put_slice(b"GET ");
        buf.put_slice(path.as_bytes());
        buf.put_slice(b" HTTP/1.1\r\n");
        
        // Add Host header if missing
        if headers.get(b"host").is_none() {
            buf.put_slice(b"Host: localhost\r\n");
        }
        
        // Add Connection: keep-alive
        buf.put_slice(b"Connection: keep-alive\r\n");
        buf.put_slice(b"Accept: */*\r\n");
        buf.put_slice(b"\r\n");
        
        std::mem::take(buf)
    }

    /// Handle simple response (fast path)
    pub fn handle_response(&mut self, status: u16, body: &[u8]) -> BytesMut {
        let buf = if body.len() < 1024 { &mut self.small_buffer } 
                  else if body.len() < 8192 { &mut self.medium_buffer }
                  else { &mut self.large_buffer };
        buf.clear();
        
        buf.put_slice(b"HTTP/1.1 ");
        buf.put_slice(status.to_string().as_bytes());
        buf.put_slice(b" OK\r\n");
        buf.put_slice(b"Connection: keep-alive\r\n");
        buf.put_slice(b"Content-Type: text/plain\r\n");
        buf.put_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
        buf.put_slice(b"\r\n");
        buf.put_slice(body);
        
        std::mem::take(buf)
    }
}

impl Default for FastPathHandler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HeaderMap;
    use bytes::Bytes;

    #[test]
    fn test_encode_request() {
        let mut buf = BytesMut::new();
        let mut headers = HeaderMap::new();
        headers.insert(Bytes::from_static(b"host"), Bytes::from_static(b"example.com"));
        
        let request = Http1Request {
            method: "GET".to_string(),
            path: "/test".to_string(),
            version: HttpVersion::Http11,
            headers,
            body: ZeroCopyBuffer::empty(),
            keep_alive: true,
            content_length: None,
            chunked: false,
        };
        
        Http1Codec::encode_request(&request, &mut buf);
        let s = std::str::from_utf8(&buf).unwrap();
        assert!(s.starts_with("GET /test HTTP/1.1\r\n"));
        assert!(s.contains("Host: example.com\r\n"));
        assert!(s.contains("Connection: keep-alive\r\n"));
    }

    #[test]
    fn test_encode_response() {
        let mut buf = BytesMut::new();
        let headers = HeaderMap::new();
        
        let response = Http1Response {
            version: HttpVersion::Http11,
            status: 200,
            reason: "OK".to_string(),
            headers,
            body: ZeroCopyBuffer::new(Bytes::from_static(b"Hello")),
            keep_alive: true,
            content_length: Some(5),
            chunked: false,
        };
        
        Http1Codec::encode_response(&response, &mut buf);
        let s = std::str::from_utf8(&buf).unwrap();
        assert!(s.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(s.contains("Content-Length: 5\r\n"));
        assert!(s.contains("Connection: keep-alive\r\n"));
        assert!(s.ends_with("Hello"));
    }

    #[test]
    fn test_chunked_encoding() {
        let mut buf = BytesMut::new();
        let body = ZeroCopyBuffer::new(Bytes::from_static(b"Hello World"));
        Http1Codec::encode_chunked_body(&body, &mut buf);
        let s = std::str::from_utf8(&buf).unwrap();
        assert!(s.starts_with("b\r\n")); // 11 in hex
        assert!(s.contains("Hello World"));
        assert!(s.ends_with("0\r\n\r\n"));
    }

    #[test]
    fn test_keep_alive_config() {
        let config = KeepAliveConfig::default();
        assert!(config.enabled);
        assert_eq!(config.max_requests, crate::DEFAULT_MAX_REQUESTS_PER_CONNECTION);
    }
}