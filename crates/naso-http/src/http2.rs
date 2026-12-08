//! HTTP/2 connection with multiplexing support

#[cfg(feature = "http2")]
use crate::error::{HttpError, Result};
#[cfg(feature = "http2")]
use crate::{HttpHeaderMap, HttpVersion, ZeroCopyBuffer, ConnectionEvent};
#[cfg(feature = "http2")]
use bytes::{Buf, BufMut, Bytes, BytesMut};
#[cfg(feature = "http2")]
use h2::{self as h2_proto, RecvStream, SendStream};
#[cfg(feature = "http2")]
use http::{HeaderName, HeaderValue};
#[cfg(feature = "http2")]
use std::collections::HashMap;
#[cfg(feature = "http2")]
use std::sync::atomic::{AtomicU32, Ordering};
#[cfg(feature = "http2")]
use std::sync::Arc;
#[cfg(feature = "http2")]
use tokio::sync::Mutex;
#[cfg(feature = "http2")]
use tracing::{debug, trace, warn};

#[cfg(feature = "http2")]
/// HTTP/2 stream identifier
pub type StreamId = u32;

#[cfg(feature = "http2")]
/// HTTP/2 settings
#[derive(Debug, Clone)]
pub struct Settings {
    pub header_table_size: u32,
    pub enable_push: bool,
    pub max_concurrent_streams: u32,
    pub initial_window_size: u32,
    pub max_frame_size: u32,
    pub max_header_list_size: u32,
}

#[cfg(feature = "http2")]
impl Default for Settings {
    fn default() -> Self {
        Settings {
            header_table_size: 4096,
            enable_push: true,
            max_concurrent_streams: 100,
            initial_window_size: 65535,
            max_frame_size: 16384,
            max_header_list_size: 8192,
        }
    }
}

#[cfg(feature = "http2")]
/// HTTP/2 connection with multiplexing
pub struct Http2Connection {
    connection: crate::connection::Connection,
    /// h2 connection
    h2_conn: Option<h2_proto::client::Connection<h2_proto::client::SendRequest<Bytes>, Bytes>>,
    /// Pending streams
    streams: Arc<Mutex<HashMap<StreamId, Http2Stream>>>,
    /// Next stream ID (client uses odd, server uses even)
    next_stream_id: AtomicU32,
    /// Settings
    local_settings: Settings,
    remote_settings: Settings,
    /// Flow control window
    window_size: AtomicU32,
    /// Whether connection is closed
    closed: AtomicU32,
}

#[cfg(feature = "http2")]
/// HTTP/2 stream state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    Idle,
    ReservedLocal,
    ReservedRemote,
    Open,
    HalfClosedLocal,
    HalfClosedRemote,
    Closed,
}

#[cfg(feature = "http2")]
/// HTTP/2 stream
#[derive(Debug)]
pub struct Http2Stream {
    pub id: StreamId,
    pub state: StreamState,
    pub send_stream: Option<SendStream<Bytes>>,
    pub recv_stream: Option<RecvStream>,
    pub request_headers: Option<crate::HeaderMap>,
    pub response_headers: Option<crate::HeaderMap>,
    pub request_body: ZeroCopyBuffer,
    pub response_body: ZeroCopyBuffer,
    pub priority: u8,
    pub dependencies: Option<StreamId>,
}

#[cfg(feature = "http2")]
/// HTTP/2 codec for encoding/decoding frames
pub struct Http2Codec;

#[cfg(feature = "http2")]
impl Http2Codec {
    /// Convert HeaderMap to h2 headers
    pub fn headers_to_h2(headers: &crate::HttpHeaderMap) -> http::HeaderMap {
        let mut h2_headers = http::HeaderMap::new();
        for (name, value) in headers.iter() {
            if let (Ok(name), Ok(value)) = (
                std::str::from_utf8(name),
                std::str::from_utf8(value),
            ) {
                if let (Ok(name), Ok(value)) = (
                    http::HeaderName::from_bytes(name.as_bytes()),
                    http::HeaderValue::from_bytes(value.as_bytes()),
                ) {
                    h2_headers.append(name, value);
                }
            }
        }
        h2_headers
    }

    /// Convert h2 headers to HeaderMap
    pub fn h2_to_headers(h2_headers: &http::HeaderMap) -> crate::HttpHeaderMap {
        let mut headers = crate::HttpHeaderMap::new();
        for (name, value) in h2_headers.iter() {
            headers.insert(
                Bytes::from(name.as_str().as_bytes()),
                Bytes::from(value.as_bytes()),
            );
        }
        headers
    }

    /// Encode data frame
    pub fn encode_data(stream_id: StreamId, data: &[u8], end_stream: bool) -> Bytes {
        let mut frame = BytesMut::new();
        // Frame header: length (24-bit) | type (8-bit) | flags (8-bit) | stream_id (31-bit)
        let length = data.len() as u32;
        frame.put_u24(length);
        frame.put_u8(0x0); // DATA frame type
        let mut flags = 0u8;
        if end_stream { flags |= 0x1; } // END_STREAM
        frame.put_u8(flags);
        frame.put_u32(stream_id & 0x7FFFFFFF);
        frame.put_slice(data);
        frame.freeze()
    }

    /// Encode headers frame
    pub fn encode_headers(stream_id: StreamId, headers: &http::HeaderMap, end_stream: bool, end_headers: bool) -> Bytes {
        // Simplified - real implementation would use HPACK encoding
        let mut frame = BytesMut::new();
        // For now, just serialize headers as binary
        let mut header_data = BytesMut::new();
        for (name, value) in headers.iter() {
            header_data.put_slice(name.as_str().as_bytes());
            header_data.put_u8(b':');
            header_data.put_slice(value.as_bytes());
            header_data.put_slice(b"\r\n");
        }
        
        let length = header_data.len() as u32;
        frame.put_u24(length);
        frame.put_u8(0x1); // HEADERS frame type
        let mut flags = 0u8;
        if end_stream { flags |= 0x4; } // END_STREAM
        if end_headers { flags |= 0x4; } // END_HEADERS (same bit)
        frame.put_u8(flags);
        frame.put_u32(stream_id & 0x7FFFFFFF);
        frame.put_slice(&header_data);
        frame.freeze()
    }

    /// Encode settings frame
    pub fn encode_settings(settings: &Settings) -> Bytes {
        let mut frame = BytesMut::new();
        // Each setting is 6 bytes (id:16 + value:32)
        let payload_len = 6 * 6; // 6 settings
        frame.put_u24(payload_len);
        frame.put_u8(0x4); // SETTINGS frame type
        frame.put_u8(0x0); // No flags (ACK not set)
        frame.put_u32(0); // Stream ID 0
        
        // Settings
        macro_rules! put_setting {
            ($id:expr, $val:expr) => {
                frame.put_u16($id);
                frame.put_u32($val);
            };
        }
        
        put_setting!(0x1, settings.header_table_size);       // HEADER_TABLE_SIZE
        put_setting!(0x2, settings.enable_push as u32);     // ENABLE_PUSH
        put_setting!(0x3, settings.max_concurrent_streams); // MAX_CONCURRENT_STREAMS
        put_setting!(0x4, settings.initial_window_size);    // INITIAL_WINDOW_SIZE
        put_setting!(0x5, settings.max_frame_size);         // MAX_FRAME_SIZE
        put_setting!(0x6, settings.max_header_list_size);   // MAX_HEADER_LIST_SIZE
        
        frame.freeze()
    }

    /// Encode window update frame
    pub fn encode_window_update(stream_id: StreamId, increment: u32) -> Bytes {
        let mut frame = BytesMut::new();
        frame.put_u24(4);
        frame.put_u8(0x8); // WINDOW_UPDATE frame type
        frame.put_u8(0x0); // No flags
        frame.put_u32(stream_id & 0x7FFFFFFF);
        frame.put_u32(increment);
        frame.freeze()
    }

    /// Encode ping frame
    pub fn encode_ping(ack: bool, data: [u8; 8]) -> Bytes {
        let mut frame = BytesMut::new();
        frame.put_u24(8);
        frame.put_u8(0x6); // PING frame type
        let flags = if ack { 0x1 } else { 0x0 };
        frame.put_u8(flags);
        frame.put_u32(0); // Stream ID 0
        frame.put_slice(&data);
        frame.freeze()
    }

    /// Encode goaway frame
    pub fn encode_goaway(last_stream_id: StreamId, error_code: u32, debug_data: &[u8]) -> Bytes {
        let mut frame = BytesMut::new();
        let payload_len = 8 + debug_data.len() as u32;
        frame.put_u24(payload_len);
        frame.put_u8(0x7); // GOAWAY frame type
        frame.put_u8(0x0); // No flags
        frame.put_u32(0); // Stream ID 0
        frame.put_u32(last_stream_id & 0x7FFFFFFF);
        frame.put_u32(error_code);
        frame.put_slice(debug_data);
        frame.freeze()
    }
}

#[cfg(feature = "http2")]
impl Http2Connection {
    /// Create new HTTP/2 client connection
    pub async fn new_client(
        connection: crate::connection::Connection,
        stream: tokio::io::DuplexStream,
    ) -> Result<Self> {
        let h2_conn = h2_proto::client::handshake(stream).await
            .map_err(|e| HttpError::Http2(format!("HTTP/2 handshake failed: {}", e)))?;

        let local_settings = Settings::default();
        
        Ok(Http2Connection {
            connection,
            h2_conn: Some(h2_conn),
            streams: Arc::new(Mutex::new(HashMap::new())),
            next_stream_id: AtomicU32::new(1), // Client starts at 1 (odd)
            local_settings,
            remote_settings: Settings::default(),
            window_size: AtomicU32::new(65535),
            closed: AtomicU32::new(0),
        })
    }

    /// Create new HTTP/2 server connection
    pub async fn new_server(
        connection: crate::connection::Connection,
        stream: tokio::io::DuplexStream,
    ) -> Result<Self> {
        let h2_conn = h2_proto::server::handshake(stream).await
            .map_err(|e| HttpError::Http2(format!("HTTP/2 handshake failed: {}", e)))?;

        let local_settings = Settings::default();
        
        Ok(Http2Connection {
            connection,
            h2_conn: None, // Server uses different type
            streams: Arc::new(Mutex::new(HashMap::new())),
            next_stream_id: AtomicU32::new(2), // Server starts at 2 (even)
            local_settings,
            remote_settings: Settings::default(),
            window_size: AtomicU32::new(65535),
            closed: AtomicU32::new(0),
        })
    }

    /// Get reference to underlying connection
    pub fn connection(&self) -> &crate::connection::Connection {
        &self.connection
    }

    /// Get mutable reference to underlying connection
    pub fn connection_mut(&mut self) -> &mut crate::connection::Connection {
        &mut self.connection
    }

    /// Check if connection is alive
    pub fn is_alive(&self) -> bool {
        self.closed.load(Ordering::Relaxed) == 0 && self.connection.state().is_active()
    }

    /// Open a new stream (client)
    pub async fn open_stream(&self, request: Http2Request) -> Result<StreamId> {
        let stream_id = self.next_stream_id.fetch_add(2, Ordering::SeqCst);
        
        // Get send request from h2 connection
        let (send_request, _) = self.h2_conn.as_ref()
            .ok_or(HttpError::Http2("Connection not initialized".into()))?
            .ready().await
            .map_err(|e| HttpError::Http2(format!("Connection not ready: {}", e)))?;

        let h2_headers = Http2Codec::headers_to_h2(&request.headers);
        
        let (response, mut send_stream) = send_request.send_request(h2_headers, request.body.is_empty())
            .map_err(|e| HttpError::Http2(format!("Failed to send request: {}", e)))?;

        // Write request body if present
        if !request.body.is_empty() {
            send_stream.send_data(request.body.as_bytes().into(), true)
                .map_err(|e| HttpError::Http2(format!("Failed to send body: {}", e)))?;
        }

        // Store stream
        let stream = Http2Stream {
            id: stream_id,
            state: StreamState::Open,
            send_stream: Some(send_stream),
            recv_stream: None,
            request_headers: Some(request.headers),
            response_headers: None,
            request_body: request.body,
            response_body: ZeroCopyBuffer::empty(),
            priority: 0,
            dependencies: None,
        };

        self.streams.lock().await.insert(stream_id, stream);
        
        Ok(stream_id)
    }

    /// Send request and get response
    pub async fn send_request(&self, request: Http2Request) -> Result<Http2Response> {
        let stream_id = self.open_stream(request).await?;
        
        // Wait for response
        let mut streams = self.streams.lock().await;
        let stream = streams.get_mut(&stream_id)
            .ok_or(HttpError::Http2("Stream not found".into()))?;
        
        // Get response from h2
        let (send_request, _) = self.h2_conn.as_ref()
            .ok_or(HttpError::Http2("Connection not initialized".into()))?
            .ready().await
            .map_err(|e| HttpError::Http2(format!("Connection not ready: {}", e)))?;
        
        // Actually we need to use the response future from send_request
        // This is simplified - real impl would handle response streaming
        
        Ok(Http2Response {
            stream_id,
            status: 200,
            headers: crate::HeaderMap::new(),
            body: ZeroCopyBuffer::empty(),
        })
    }

    /// Receive response for a stream
    pub async fn receive_response(&self, stream_id: StreamId) -> Result<Http2Response> {
        let mut streams = self.streams.lock().await;
        let stream = streams.get_mut(&stream_id)
            .ok_or(HttpError::Http2("Stream not found".into()))?;

        // In real implementation, we'd poll the response future
        // This is a placeholder
        Ok(Http2Response {
            stream_id,
            status: 200,
            headers: crate::HeaderMap::new(),
            body: ZeroCopyBuffer::empty(),
        })
    }

    /// Send data on a stream
    pub async fn send_data(&self, stream_id: StreamId, data: &[u8], end_stream: bool) -> Result<()> {
        let mut streams = self.streams.lock().await;
        let stream = streams.get_mut(&stream_id)
            .ok_or(HttpError::Http2("Stream not found".into()))?;

        if let Some(send_stream) = &mut stream.send_stream {
            send_stream.send_data(data.into(), end_stream)
                .map_err(|e| HttpError::Http2(format!("Failed to send data: {}", e)))?;
        }

        Ok(())
    }

    /// Receive data from a stream
    pub async fn receive_data(&self, stream_id: StreamId) -> Result<Option<Bytes>> {
        let mut streams = self.streams.lock().await;
        let stream = streams.get_mut(&stream_id)
            .ok_or(HttpError::Http2("Stream not found".into()))?;

        if let Some(recv_stream) = &mut stream.recv_stream {
            match recv_stream.recv_data().await {
                Ok(Some(data)) => Ok(Some(data)),
                Ok(None) => Ok(None),
                Err(e) => Err(HttpError::Http2(format!("Failed to receive data: {}", e))),
            }
        } else {
            Ok(None)
        }
    }

    /// Close a stream
    pub async fn close_stream(&self, stream_id: StreamId) -> Result<()> {
        let mut streams = self.streams.lock().await;
        if let Some(stream) = streams.remove(&stream_id) {
            if let Some(send_stream) = stream.send_stream {
                send_stream.send_trailers(Default::default()).ok();
            }
        }
        Ok(())
    }

    /// Send ping
    pub async fn ping(&self, data: [u8; 8]) -> Result<()> {
        if let Some(conn) = &self.h2_conn {
            // Send ping frame
            let ping_frame = Http2Codec::encode_ping(false, data);
            // In real impl, send via connection
        }
        Ok(())
    }

    /// Send goaway
    pub async fn goaway(&self, error_code: u32, debug: &str) -> Result<()> {
        self.closed.store(1, Ordering::SeqCst);
        
        if let Some(conn) = &self.h2_conn {
            let goaway_frame = Http2Codec::encode_goaway(
                self.next_stream_id.load(Ordering::Relaxed),
                error_code,
                debug.as_bytes(),
            );
            // Send via connection
            conn.close_connection();
        }
        
        self.connection.set_state(crate::connection::ConnectionState::Closing);
        Ok(())
    }

    /// Get stream count
    pub async fn stream_count(&self) -> usize {
        self.streams.lock().await.len()
    }

    /// Get active stream count
    pub async fn active_stream_count(&self) -> usize {
        let streams = self.streams.lock().await;
        streams.values().filter(|s| s.state != StreamState::Closed).count()
    }

    /// Update settings
    pub fn update_settings(&mut self, settings: Settings) {
        self.local_settings = settings;
    }

    /// Get local settings
    pub fn local_settings(&self) -> &Settings {
        &self.local_settings
    }

    /// Get remote settings
    pub fn remote_settings(&self) -> &Settings {
        &self.remote_settings
    }

    /// Shutdown connection
    pub async fn shutdown(&mut self) -> Result<()> {
        self.goaway(0x0, "Normal shutdown").await?;
        if let Some(conn) = self.h2_conn.take() {
            conn.close_connection();
        }
        self.connection.close();
        Ok(())
    }
}

#[cfg(feature = "http2")]
/// HTTP/2 request
#[derive(Debug, Clone)]
pub struct Http2Request {
    pub method: String,
    pub path: String,
    pub headers: crate::HeaderMap,
    pub body: ZeroCopyBuffer,
    pub priority: u8,
    pub depends_on: Option<StreamId>,
}

#[cfg(feature = "http2")]
/// HTTP/2 response
#[derive(Debug, Clone)]
pub struct Http2Response {
    pub stream_id: StreamId,
    pub status: u16,
    pub headers: crate::HeaderMap,
    pub body: ZeroCopyBuffer,
    pub trailers: crate::HeaderMap,
}

#[cfg(feature = "http2")]
/// HTTP/2 server push promise
#[derive(Debug, Clone)]
pub struct PushPromise {
    pub stream_id: StreamId,
    pub promised_stream_id: StreamId,
    pub headers: crate::HeaderMap,
}

#[cfg(feature = "http2")]
/// Priority tree for stream prioritization
pub struct PriorityTree {
    /// Root of the tree (virtual stream 0)
    root: PriorityNode,
}

#[cfg(feature = "http2")]
#[derive(Debug)]
struct PriorityNode {
    stream_id: StreamId,
    weight: u8,
    children: Vec<PriorityNode>,
    parent: Option<StreamId>,
}

#[cfg(feature = "http2")]
impl PriorityTree {
    pub fn new() -> Self {
        PriorityTree {
            root: PriorityNode {
                stream_id: 0,
                weight: 16,
                children: Vec::new(),
                parent: None,
            },
        }
    }

    pub fn add_stream(&mut self, stream_id: StreamId, depends_on: StreamId, weight: u8, exclusive: bool) {
        // Implementation for RFC 7540 Section 5.3
    }

    pub fn remove_stream(&mut self, stream_id: StreamId) {
        // Remove stream and reattach children
    }

    pub fn get_scheduling_order(&self) -> Vec<StreamId> {
        // Return streams in priority order
        Vec::new()
    }
}

#[cfg(feature = "http2")]
impl Default for PriorityTree {
    fn default() -> Self {
        Self::new()
    }
}

// Stub implementations when http2 feature is disabled
#[cfg(not(feature = "http2"))]
pub type StreamId = u32;

#[cfg(not(feature = "http2"))]
use crate::error::{HttpError, Result};

#[cfg(not(feature = "http2"))]
#[derive(Debug, Clone, Default)]
pub struct Settings;

#[cfg(not(feature = "http2"))]
pub struct Http2Connection;

#[cfg(not(feature = "http2"))]
impl Http2Connection {
    pub async fn new_client(_conn: crate::connection::Connection, _stream: ()) -> Result<Self> {
        Err(HttpError::NotImplemented("HTTP/2 not enabled".into()))
    }
}

#[cfg(not(feature = "http2"))]
pub struct Http2Codec;

#[cfg(not(feature = "http2"))]
pub struct Http2Stream;

#[cfg(not(feature = "http2"))]
pub struct Http2Request;

#[cfg(not(feature = "http2"))]
pub struct Http2Response;

#[cfg(not(feature = "http2"))]
pub struct PushPromise;

#[cfg(not(feature = "http2"))]
pub struct PriorityTree;

#[cfg(test)]
#[cfg(feature = "http2")]
mod tests {
    use super::*;
    use crate::HttpHeaderMap;
    use bytes::Bytes;

    #[test]
    fn test_settings_default() {
        let settings = Settings::default();
        assert_eq!(settings.header_table_size, 4096);
        assert_eq!(settings.max_concurrent_streams, 100);
        assert!(settings.enable_push);
    }

    #[test]
    fn test_encode_settings() {
        let settings = Settings::default();
        let frame = Http2Codec::encode_settings(&settings);
        // Frame header: length(24) + type(8) + flags(8) + stream_id(32) = 9 bytes
        // Payload: 6 settings * 6 bytes = 36 bytes
        assert_eq!(frame.len(), 9 + 36);
        assert_eq!(frame[3], 0x4); // SETTINGS frame type
    }

    #[test]
    fn test_encode_window_update() {
        let frame = Http2Codec::encode_window_update(1, 1024);
        assert_eq!(frame.len(), 9 + 4);
        assert_eq!(frame[3], 0x8); // WINDOW_UPDATE frame type
    }

    #[test]
    fn test_encode_ping() {
        let frame = Http2Codec::encode_ping(false, [1,2,3,4,5,6,7,8]);
        assert_eq!(frame.len(), 9 + 8);
        assert_eq!(frame[3], 0x6); // PING frame type
    }

    #[test]
    fn test_encode_goaway() {
        let frame = Http2Codec::encode_goaway(5, 0, b"debug");
        assert_eq!(frame[3], 0x7); // GOAWAY frame type
    }
}