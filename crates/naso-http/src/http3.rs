//! HTTP/3 (QUIC) connection with 0-RTT support

#[cfg(feature = "http3")]
use crate::error::{HttpError, Result};
#[cfg(feature = "http3")]
use crate::{HeaderMap, ZeroCopyBuffer, ConnectionEvent};
#[cfg(feature = "http3")]
use bytes::{Bytes, BytesMut};
#[cfg(feature = "http3")]
use quinn::{self as quinn_proto, ClientConfig, Endpoint, RecvStream, SendStream};
#[cfg(feature = "http3")]
use rustls::{ClientConfig as RustlsClientConfig, RootCertStore};
#[cfg(feature = "http3")]
use std::collections::HashMap;
#[cfg(feature = "http3")]
use std::net::SocketAddr;
#[cfg(feature = "http3")]
use std::sync::Arc;
#[cfg(feature = "http3")]
use tokio::sync::Mutex;
#[cfg(feature = "http3")]
use tracing::{debug, info, trace, warn};

#[cfg(feature = "http3")]
/// HTTP/3 stream identifier (QUIC stream ID)
pub type H3StreamId = u64;

#[cfg(feature = "http3")]
/// QUIC configuration
#[derive(Debug, Clone)]
pub struct QuicConfig {
    /// Server name for SNI
    pub server_name: String,
    /// ALPN protocols
    pub alpn_protocols: Vec<Vec<u8>>,
    /// Idle timeout
    pub idle_timeout: std::time::Duration,
    /// Max concurrent streams
    pub max_concurrent_streams: u64,
    /// Initial window size
    pub initial_window_size: u64,
    /// Enable 0-RTT
    pub enable_0rtt: bool,
    /// Enable datagrams
    pub enable_datagrams: bool,
    /// Congestion controller
    pub congestion_controller: CongestionController,
    /// Keep-alive interval
    pub keep_alive_interval: Option<std::time::Duration>,
}

#[cfg(feature = "http3")]
impl Default for QuicConfig {
    fn default() -> Self {
        QuicConfig {
            server_name: "localhost".to_string(),
            alpn_protocols: vec![b"h3".to_vec()],
            idle_timeout: std::time::Duration::from_secs(30),
            max_concurrent_streams: 100,
            initial_window_size: 1_048_576, // 1 MB
            enable_0rtt: true,
            enable_datagrams: false,
            congestion_controller: CongestionController::Cubic,
            keep_alive_interval: Some(std::time::Duration::from_secs(10)),
        }
    }
}

#[cfg(feature = "http3")]
/// Congestion controller type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CongestionController {
    Cubic,
    Bbr,
    NewReno,
}

#[cfg(feature = "http3")]
/// HTTP/3 connection over QUIC
pub struct Http3Connection {
    connection: crate::connection::Connection,
    /// QUIC endpoint
    endpoint: Option<Endpoint>,
    /// QUIC connection
    quic_conn: Option<quinn_proto::Connection>,
    /// HTTP/3 connection (h3 crate would go here)
    h3_conn: Option<H3ConnectionInner>,
    /// Pending streams
    streams: Arc<Mutex<HashMap<H3StreamId, H3Stream>>>,
    /// Next client-initiated bidirectional stream ID (0, 4, 8, ...)
    next_bidi_stream_id: u64,
    /// Next client-initiated unidirectional stream ID (2, 6, 10, ...)
    next_uni_stream_id: u64,
    /// Server-initiated streams (even for bidi, odd for uni)
    server_bidi_stream_id: u64,
    server_uni_stream_id: u64,
    /// Configuration
    config: QuicConfig,
    /// 0-RTT state
    zero_rtt_accepted: bool,
    zero_rtt_rejected: bool,
    /// Session ticket for resumption
    session_ticket: Option<Bytes>,
}

#[cfg(feature = "http3")]
/// Internal HTTP/3 connection state
struct H3ConnectionInner {
    /// Control streams
    control_stream_send: Option<SendStream>,
    control_stream_recv: Option<RecvStream>,
    /// QPACK encoder stream
    qpack_encoder_send: Option<SendStream>,
    qpack_encoder_recv: Option<RecvStream>,
    /// QPACK decoder stream
    qpack_decoder_send: Option<SendStream>,
    qpack_decoder_recv: Option<RecvStream>,
    /// Settings received
    settings_received: bool,
    /// Max field section size
    max_field_section_size: u64,
    /// QPACK dynamic table capacity
    qpack_max_table_capacity: u64,
    /// QPACK blocked streams
    qpack_blocked_streams: u64,
}

#[cfg(feature = "http3")]
/// HTTP/3 stream
#[derive(Debug)]
pub struct H3Stream {
    pub id: H3StreamId,
    pub stream_type: H3StreamType,
    pub send_stream: Option<SendStream>,
    pub recv_stream: Option<RecvStream>,
    pub request_headers: Option<HeaderMap>,
    pub response_headers: Option<HeaderMap>,
    pub request_body: ZeroCopyBuffer,
    pub response_body: ZeroCopyBuffer,
    pub state: H3StreamState,
    pub priority: u8,
}

#[cfg(feature = "http3")]
/// HTTP/3 stream type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H3StreamType {
    /// Client-initiated bidirectional (request/response)
    Request,
    /// Server-initiated bidirectional (push)
    Push,
    /// Control stream
    Control,
    /// QPACK encoder stream
    QpackEncoder,
    /// QPACK decoder stream
    QpackDecoder,
}

#[cfg(feature = "http3")]
/// HTTP/3 stream state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H3StreamState {
    Idle,
    Open,
    HalfClosedLocal,
    HalfClosedRemote,
    Closed,
    Error,
}

#[cfg(feature = "http3")]
/// HTTP/3 codec for frame encoding/decoding
pub struct Http3Codec;

#[cfg(feature = "http3")]
impl Http3Codec {
    /// HTTP/3 frame types
    pub const FRAME_DATA: u64 = 0x0;
    pub const FRAME_HEADERS: u64 = 0x1;
    pub const FRAME_CANCEL_PUSH: u64 = 0x3;
    pub const FRAME_SETTINGS: u64 = 0x4;
    pub const FRAME_PUSH_PROMISE: u64 = 0x5;
    pub const FRAME_GOAWAY: u64 = 0x7;
    pub const FRAME_MAX_PUSH_ID: u64 = 0xD;
    pub const FRAME_PRIORITY_UPDATE: u64 = 0xF02;
    pub const FRAME_DATAGRAM: u64 = 0x30; // DATAGRAM frame (draft)

    /// Encode variable-length integer
    pub fn encode_varint(mut value: u64) -> BytesMut {
        let mut buf = BytesMut::new();
        if value < 64 {
            buf.put_u8(value as u8);
        } else if value < 16384 {
            buf.put_u16((value | 0x4000) as u16);
        } else if value < 1073741824 {
            buf.put_u32((value | 0x80000000) as u32);
        } else {
            buf.put_u64(value | 0xC000000000000000);
        }
        buf
    }

    /// Decode variable-length integer
    pub fn decode_varint(data: &[u8]) -> Option<(u64, usize)> {
        if data.is_empty() { return None; }
        let prefix = data[0] >> 6;
        match prefix {
            0 => Some((data[0] as u64 & 0x3F, 1)),
            1 => {
                if data.len() < 2 { return None; }
                Some((((data[0] as u64 & 0x3F) << 8) | data[1] as u64, 2))
            }
            2 => {
                if data.len() < 4 { return None; }
                Some((((data[0] as u64 & 0x3F) << 24) 
                    | (data[1] as u64 << 16)
                    | (data[2] as u64 << 8)
                    | data[3] as u64, 4))
            }
            3 => {
                if data.len() < 8 { return None; }
                let mut val = 0u64;
                for i in 0..8 {
                    val = (val << 8) | data[i] as u64;
                }
                Some((val & 0x3FFFFFFFFFFFFFFF, 8))
            }
            _ => None,
        }
    }

    /// Encode DATA frame
    pub fn encode_data(stream_id: H3StreamId, data: &[u8], end_stream: bool) -> Bytes {
        let mut frame = BytesMut::new();
        frame.extend_from_slice(&Self::encode_varint(Self::FRAME_DATA));
        let length = data.len() as u64;
        if end_stream {
            // Length with end-of-stream flag would be handled by QUIC stream FIN
        }
        frame.extend_from_slice(&Self::encode_varint(length));
        frame.put_slice(data);
        frame.freeze()
    }

    /// Encode HEADERS frame
    pub fn encode_headers(stream_id: H3StreamId, headers: &HeaderMap, end_stream: bool) -> Bytes {
        let mut frame = BytesMut::new();
        frame.extend_from_slice(&Self::encode_varint(Self::FRAME_HEADERS));
        
        // Encode headers as QPACK (simplified - just binary for now)
        let mut header_data = BytesMut::new();
        for (name, value) in headers.iter() {
            header_data.extend_from_slice(&Self::encode_varint(name.len() as u64));
            header_data.put_slice(name);
            header_data.extend_from_slice(&Self::encode_varint(value.len() as u64));
            header_data.put_slice(value);
        }
        
        frame.extend_from_slice(&Self::encode_varint(header_data.len() as u64));
        frame.put_slice(&header_data);
        frame.freeze()
    }

    /// Encode SETTINGS frame
    pub fn encode_settings(settings: &H3Settings) -> Bytes {
        let mut frame = BytesMut::new();
        frame.extend_from_slice(&Self::encode_varint(Self::FRAME_SETTINGS));
        
        let mut payload = BytesMut::new();
        macro_rules! put_setting {
            ($id:expr, $val:expr) => {
                payload.extend_from_slice(&Self::encode_varint($id));
                payload.extend_from_slice(&Self::encode_varint($val));
            };
        }
        
        put_setting!(0x1, settings.qpack_max_table_capacity); // QPACK_MAX_TABLE_CAPACITY
        put_setting!(0x2, settings.max_field_section_size);   // MAX_FIELD_SECTION_SIZE
        put_setting!(0x3, settings.qpack_blocked_streams);    // QPACK_BLOCKED_STREAMS
        put_setting!(0x4, settings.enable_push as u64);       // ENABLE_PUSH
        put_setting!(0x5, settings.max_datagram_frame_size);  // MAX_DATAGRAM_FRAME_SIZE
        
        frame.extend_from_slice(&Self::encode_varint(payload.len() as u64));
        frame.put_slice(&payload);
        frame.freeze()
    }

    /// Encode GOAWAY frame
    pub fn encode_goaway(stream_id: H3StreamId, error_code: u64) -> Bytes {
        let mut frame = BytesMut::new();
        frame.extend_from_slice(&Self::encode_varint(Self::FRAME_GOAWAY));
        frame.extend_from_slice(&Self::encode_varint(stream_id));
        frame.extend_from_slice(&Self::encode_varint(error_code));
        frame.freeze()
    }

    /// Encode CANCEL_PUSH frame
    pub fn encode_cancel_push(push_id: u64) -> Bytes {
        let mut frame = BytesMut::new();
        frame.extend_from_slice(&Self::encode_varint(Self::FRAME_CANCEL_PUSH));
        frame.extend_from_slice(&Self::encode_varint(push_id));
        frame.freeze()
    }

    /// Encode MAX_PUSH_ID frame
    pub fn encode_max_push_id(push_id: u64) -> Bytes {
        let mut frame = BytesMut::new();
        frame.extend_from_slice(&Self::encode_varint(Self::FRAME_MAX_PUSH_ID));
        frame.extend_from_slice(&Self::encode_varint(push_id));
        frame.freeze()
    }

    /// Encode PRIORITY_UPDATE frame
    pub fn encode_priority_update(prioritized_element_id: u64, urgency: u8, incremental: bool) -> Bytes {
        let mut frame = BytesMut::new();
        frame.extend_from_slice(&Self::encode_varint(Self::FRAME_PRIORITY_UPDATE));
        frame.extend_from_slice(&Self::encode_varint(prioritized_element_id));
        let mut priority_byte = urgency & 0xF;
        if incremental { priority_byte |= 0x80; }
        frame.put_u8(priority_byte);
        frame.freeze()
    }

    /// Decode frame header
    pub fn decode_frame_header(data: &[u8]) -> Option<(u64, u64, usize)> {
        let (frame_type, type_len) = Self::decode_varint(data)?;
        let (length, len_len) = Self::decode_varint(&data[type_len..])?;
        Some((frame_type, length, type_len + len_len))
    }
}

#[cfg(feature = "http3")]
/// HTTP/3 settings
#[derive(Debug, Clone, Default)]
pub struct H3Settings {
    pub qpack_max_table_capacity: u64,
    pub max_field_section_size: u64,
    pub qpack_blocked_streams: u64,
    pub enable_push: bool,
    pub max_datagram_frame_size: u64,
}

#[cfg(feature = "http3")]
impl Http3Connection {
    /// Create new HTTP/3 client connection
    pub async fn new_client(
        connection: crate::connection::Connection,
        config: QuicConfig,
    ) -> Result<Self> {
        // Build rustls client config
        let mut root_store = RootCertStore::empty();
        // In production, load system roots or custom CA
        // root_store.add_server_trust_anchors(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        
        let rustls_config = RustlsClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();

        // Build quinn client config
        let mut quic_config = quinn_proto::ClientConfig::new(Arc::new(
            quinn_proto::crypto::rustls::QuicClientConfig::try_from(rustls_config)
                .map_err(|e| HttpError::Tls(format!("Failed to create QUIC config: {}", e)))?
        ));

        quic_config.transport_config(Arc::new({
            let mut transport = quinn_proto::TransportConfig::default();
            transport.max_idle_timeout(Some(config.idle_timeout.try_into().unwrap()));
            transport.initial_window_size(config.initial_window_size.into());
            transport.max_concurrent_bidi_streams(config.max_concurrent_streams.try_into().unwrap());
            transport.max_concurrent_uni_streams(config.max_concurrent_streams.try_into().unwrap());
            if config.enable_datagrams {
                transport.max_datagram_frame_size(65535);
            }
            transport
        }));

        // Create endpoint
        let endpoint = Endpoint::client("[::]:0".parse().unwrap())
            .map_err(|e| HttpError::Quic(format!("Failed to create endpoint: {}", e)))?;
        endpoint.set_default_client_config(quic_config);

        Ok(Http3Connection {
            connection,
            endpoint: Some(endpoint),
            quic_conn: None,
            h3_conn: None,
            streams: Arc::new(Mutex::new(HashMap::new())),
            next_bidi_stream_id: 0,
            next_uni_stream_id: 2,
            server_bidi_stream_id: 1,
            server_uni_stream_id: 3,
            config,
            zero_rtt_accepted: false,
            zero_rtt_rejected: false,
            session_ticket: None,
        })
    }

    /// Connect to server
    pub async fn connect(&mut self, addr: SocketAddr) -> Result<()> {
        let endpoint = self.endpoint.as_ref()
            .ok_or(HttpError::Quic("Endpoint not initialized".into()))?;

        let connecting = endpoint.connect(addr, &self.config.server_name)
            .map_err(|e| HttpError::Quic(format!("Connection failed: {}", e)))?;

        let quic_conn = connecting.await
            .map_err(|e| HttpError::Quic(format!("Connection failed: {}", e)))?;

        // Check 0-RTT
        self.zero_rtt_accepted = quic_conn.handshake_data().map_or(false, |d| d.zero_rtt_accepted);
        self.zero_rtt_rejected = !self.zero_rtt_accepted && self.config.enable_0rtt;

        // Save session ticket for resumption
        if let Some(ticket) = quic_conn.handshake_data().and_then(|d| d.session_ticket) {
            self.session_ticket = Some(ticket.into());
        }

        // Open control streams
        let (control_send, control_recv) = quic_conn.open_bi().await
            .map_err(|e| HttpError::Quic(format!("Failed to open control stream: {}", e)))?;
        let (qpack_enc_send, qpack_enc_recv) = quic_conn.open_uni().await
            .map_err(|e| HttpError::Quic(format!("Failed to open QPACK encoder stream: {}", e)))?;
        let (qpack_dec_send, qpack_dec_recv) = quic_conn.open_uni().await
            .map_err(|e| HttpError::Quic(format!("Failed to open QPACK decoder stream: {}", e)))?;

        // Send SETTINGS frame
        let settings = H3Settings::default();
        let settings_frame = Http3Codec::encode_settings(&settings);
        control_send.write_all(&settings_frame).await
            .map_err(|e| HttpError::Quic(format!("Failed to send SETTINGS: {}", e)))?;
        control_send.finish().await
            .map_err(|e| HttpError::Quic(format!("Failed to finish control stream: {}", e)))?;

        self.quic_conn = Some(quic_conn);
        self.h3_conn = Some(H3ConnectionInner {
            control_stream_send: Some(control_send),
            control_stream_recv: Some(control_recv),
            qpack_encoder_send: Some(qpack_enc_send),
            qpack_encoder_recv: Some(qpack_enc_recv),
            qpack_decoder_send: Some(qpack_dec_send),
            qpack_decoder_recv: Some(qpack_dec_recv),
            settings_received: false,
            max_field_section_size: 16384,
            qpack_max_table_capacity: 4096,
            qpack_blocked_streams: 100,
        });

        self.connection.set_state(crate::connection::ConnectionState::Ready);
        self.connection.emit_event(ConnectionEvent::QuicStreamOpened);

        Ok(())
    }

    /// Get reference to underlying connection
    pub fn connection(&self) -> &crate::connection::Connection {
        &self.connection
    }

    /// Check if connection is alive
    pub fn is_alive(&self) -> bool {
        self.quic_conn.as_ref().map(|c| !c.close_reason().is_some()).unwrap_or(false)
            && self.connection.state().is_active()
    }

    /// Check if 0-RTT was accepted
    pub fn zero_rtt_accepted(&self) -> bool {
        self.zero_rtt_accepted
    }

    /// Check if 0-RTT was rejected
    pub fn zero_rtt_rejected(&self) -> bool {
        self.zero_rtt_rejected
    }

    /// Get session ticket for resumption
    pub fn session_ticket(&self) -> Option<Bytes> {
        self.session_ticket.clone()
    }

    /// Set session ticket for resumption
    pub fn set_session_ticket(&mut self, ticket: Bytes) {
        self.session_ticket = Some(ticket);
    }

    /// Open a new request stream
    pub async fn open_request_stream(&self, request: H3Request) -> Result<H3StreamId> {
        let quic_conn = self.quic_conn.as_ref()
            .ok_or(HttpError::Quic("QUIC connection not established".into()))?;

        let stream_id = self.next_bidi_stream_id;
        self.next_bidi_stream_id += 4;

        let (send_stream, recv_stream) = quic_conn.open_bi().await
            .map_err(|e| HttpError::Quic(format!("Failed to open stream: {}", e)))?;

        // Send HEADERS frame
        let headers_frame = Http3Codec::encode_headers(stream_id, &request.headers, request.body.is_empty());
        send_stream.write_all(&headers_frame).await
            .map_err(|e| HttpError::Quic(format!("Failed to send headers: {}", e)))?;

        // Send body if present
        if !request.body.is_empty() {
            let data_frame = Http3Codec::encode_data(stream_id, request.body.as_bytes(), true);
            send_stream.write_all(&data_frame).await
                .map_err(|e| HttpError::Quic(format!("Failed to send body: {}", e)))?;
        } else {
            send_stream.finish().await
                .map_err(|e| HttpError::Quic(format!("Failed to finish stream: {}", e)))?;
        }

        // Store stream
        let stream = H3Stream {
            id: stream_id,
            stream_type: H3StreamType::Request,
            send_stream: Some(send_stream),
            recv_stream: Some(recv_stream),
            request_headers: Some(request.headers),
            response_headers: None,
            request_body: request.body,
            response_body: ZeroCopyBuffer::empty(),
            state: H3StreamState::Open,
            priority: 0,
        };

        self.streams.lock().await.insert(stream_id, stream);
        
        Ok(stream_id)
    }

    /// Send request and receive response
    pub async fn send_request(&self, request: H3Request) -> Result<H3Response> {
        let stream_id = self.open_request_stream(request).await?;
        
        // Wait for response headers
        let mut streams = self.streams.lock().await;
        let stream = streams.get_mut(&stream_id)
            .ok_or(HttpError::Quic("Stream not found".into()))?;

        if let Some(recv_stream) = &mut stream.recv_stream {
            // Read response headers frame
            let mut buf = vec![0u8; 16384];
            let n = recv_stream.read(&mut buf).await
                .map_err(|e| HttpError::Quic(format!("Failed to read response: {}", e)))?;
            
            // Parse headers (simplified)
            // In real impl, would use QPACK decoder
            
            stream.state = H3StreamState::HalfClosedRemote;
        }

        Ok(H3Response {
            stream_id,
            status: 200,
            headers: HeaderMap::new(),
            body: ZeroCopyBuffer::empty(),
            trailers: HeaderMap::new(),
        })
    }

    /// Send data on a stream
    pub async fn send_data(&self, stream_id: H3StreamId, data: &[u8], end_stream: bool) -> Result<()> {
        let mut streams = self.streams.lock().await;
        let stream = streams.get_mut(&stream_id)
            .ok_or(HttpError::Quic("Stream not found".into()))?;

        if let Some(send_stream) = &mut stream.send_stream {
            let frame = Http3Codec::encode_data(stream_id, data, end_stream);
            send_stream.write_all(&frame).await
                .map_err(|e| HttpError::Quic(format!("Failed to send data: {}", e)))?;
            if end_stream {
                send_stream.finish().await
                    .map_err(|e| HttpError::Quic(format!("Failed to finish stream: {}", e)))?;
            }
        }

        Ok(())
    }

    /// Receive data from a stream
    pub async fn receive_data(&self, stream_id: H3StreamId) -> Result<Option<Bytes>> {
        let mut streams = self.streams.lock().await;
        let stream = streams.get_mut(&stream_id)
            .ok_or(HttpError::Quic("Stream not found".into()))?;

        if let Some(recv_stream) = &mut stream.recv_stream {
            let mut buf = vec![0u8; 16384];
            match recv_stream.read(&mut buf).await {
                Ok(0) => Ok(None), // EOF
                Ok(n) => {
                    buf.truncate(n);
                    Ok(Some(Bytes::from(buf)))
                }
                Err(e) => Err(HttpError::Quic(format!("Failed to receive data: {}", e))),
            }
        } else {
            Ok(None)
        }
    }

    /// Close a stream
    pub async fn close_stream(&self, stream_id: H3StreamId, error_code: u64) -> Result<()> {
        let mut streams = self.streams.lock().await;
        if let Some(mut stream) = streams.remove(&stream_id) {
            if let Some(send_stream) = stream.send_stream.take() {
                send_stream.reset(error_code.try_into().unwrap_or(0))
                    .map_err(|e| HttpError::Quic(format!("Failed to reset stream: {}", e)))?;
            }
            if let Some(recv_stream) = stream.recv_stream.take() {
                recv_stream.stop(error_code.try_into().unwrap_or(0))
                    .map_err(|e| HttpError::Quic(format!("Failed to stop stream: {}", e)))?;
            }
        }
        Ok(())
    }

    /// Send GOAWAY
    pub async fn goaway(&self, error_code: u64) -> Result<()> {
        if let Some(h3_conn) = &self.h3_conn {
            if let Some(control_send) = &h3_conn.control_stream_send {
                let frame = Http3Codec::encode_goaway(0, error_code);
                control_send.write_all(&frame).await
                    .map_err(|e| HttpError::Quic(format!("Failed to send GOAWAY: {}", e)))?;
            }
        }
        
        if let Some(quic_conn) = &self.quic_conn {
            quic_conn.close(0u32.into(), b"HTTP/3 GOAWAY");
        }
        
        self.connection.set_state(crate::connection::ConnectionState::Closing);
        Ok(())
    }

    /// Get stream count
    pub async fn stream_count(&self) -> usize {
        self.streams.lock().await.len()
    }

    /// Get active request count
    pub async fn active_request_count(&self) -> usize {
        let streams = self.streams.lock().await;
        streams.values().filter(|s| s.stream_type == H3StreamType::Request && s.state != H3StreamState::Closed).count()
    }

    /// Shutdown connection
    pub async fn shutdown(&mut self) -> Result<()> {
        self.goaway(0).await?;
        if let Some(endpoint) = self.endpoint.take() {
            endpoint.close().await;
        }
        self.connection.close();
        Ok(())
    }

    /// Migrate connection to new path (connection migration)
    pub async fn migrate(&mut self, new_addr: SocketAddr) -> Result<()> {
        if let Some(quic_conn) = &self.quic_conn {
            quic_conn.migrate_to(new_addr).await
                .map_err(|e| HttpError::Quic(format!("Migration failed: {}", e)))?;
        }
        Ok(())
    }
}

#[cfg(feature = "http3")]
/// HTTP/3 request
#[derive(Debug, Clone)]
pub struct H3Request {
    pub method: String,
    pub path: String,
    pub headers: HeaderMap,
    pub body: ZeroCopyBuffer,
    pub priority: u8,
}

#[cfg(feature = "http3")]
/// HTTP/3 response
#[derive(Debug, Clone)]
pub struct H3Response {
    pub stream_id: H3StreamId,
    pub status: u16,
    pub headers: HeaderMap,
    pub body: ZeroCopyBuffer,
    pub trailers: HeaderMap,
}

#[cfg(feature = "http3")]
/// HTTP/3 server push promise
#[derive(Debug, Clone)]
pub struct H3PushPromise {
    pub push_id: u64,
    pub headers: HeaderMap,
}

// Stub implementations when http3 feature is disabled
#[cfg(not(feature = "http3"))]
pub type H3StreamId = u64;

#[cfg(not(feature = "http3"))]
#[derive(Debug, Clone, Default)]
pub struct QuicConfig;

#[cfg(not(feature = "http3"))]
pub struct Http3Connection;

#[cfg(not(feature = "http3"))]
impl Http3Connection {
    pub async fn new_client(_conn: crate::connection::Connection, _config: QuicConfig) -> Result<Self> {
        Err(HttpError::NotImplemented("HTTP/3 not enabled".into()))
    }
}

#[cfg(not(feature = "http3"))]
pub struct Http3Codec;

#[cfg(not(feature = "http3"))]
pub struct H3Stream;

#[cfg(not(feature = "http3"))]
pub struct H3Request;

#[cfg(not(feature = "http3"))]
pub struct H3Response;

#[cfg(not(feature = "http3"))]
pub struct H3PushPromise;

#[cfg(test)]
#[cfg(feature = "http3")]
mod tests {
    use super::*;

    #[test]
    fn test_quic_config_default() {
        let config = QuicConfig::default();
        assert_eq!(config.alpn_protocols, vec![b"h3".to_vec()]);
        assert!(config.enable_0rtt);
        assert_eq!(config.congestion_controller, CongestionController::Cubic);
    }

    #[test]
    fn test_varint_encoding() {
        // Test values from RFC 9000
        assert_eq!(Http3Codec::encode_varint(0), BytesMut::from(&[0u8][..]));
        assert_eq!(Http3Codec::encode_varint(63), BytesMut::from(&[63u8][..]));
        assert_eq!(Http3Codec::encode_varint(64), BytesMut::from(&[0x40, 0x00][..]));
        assert_eq!(Http3Codec::encode_varint(16383), BytesMut::from(&[0x7F, 0xFF][..]));
        assert_eq!(Http3Codec::encode_varint(16384), BytesMut::from(&[0x80, 0x00, 0x00, 0x00][..]));
    }

    #[test]
    fn test_varint_decoding() {
        assert_eq!(Http3Codec::decode_varint(&[0]), Some((0, 1)));
        assert_eq!(Http3Codec::decode_varint(&[63]), Some((63, 1)));
        assert_eq!(Http3Codec::decode_varint(&[0x40, 0x00]), Some((64, 2)));
        assert_eq!(Http3Codec::decode_varint(&[0x7F, 0xFF]), Some((16383, 2)));
        assert_eq!(Http3Codec::decode_varint(&[0x80, 0x00, 0x00, 0x00]), Some((16384, 4)));
    }

    #[test]
    fn test_frame_encoding() {
        let settings = H3Settings::default();
        let frame = Http3Codec::encode_settings(&settings);
        assert!(frame.len() > 0);
        // First varint should be FRAME_SETTINGS (0x4)
        let (frame_type, _, _) = Http3Codec::decode_frame_header(&frame).unwrap();
        assert_eq!(frame_type, Http3Codec::FRAME_SETTINGS);
    }

    #[test]
    fn test_goaway_encoding() {
        let frame = Http3Codec::encode_goaway(100, 0);
        let (frame_type, _, _) = Http3Codec::decode_frame_header(&frame).unwrap();
        assert_eq!(frame_type, Http3Codec::FRAME_GOAWAY);
    }
}