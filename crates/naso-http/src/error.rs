//! Error types for Naso HTTP

use thiserror::Error;

#[derive(Error, Debug, Clone)]
pub enum HttpError {
    #[error("I/O error: {0}")]
    Io(String),

    #[error("Connection closed")]
    ConnectionClosed,

    #[error("Connection timeout")]
    Timeout,

    #[error("TLS error: {0}")]
    Tls(String),

    #[error("Protocol error: {0}")]
    Protocol(String),

    #[error("Invalid header: {0}")]
    InvalidHeader(String),

    #[error("Header too large")]
    HeaderTooLarge,

    #[error("Body too large")]
    BodyTooLarge,

    #[error("Invalid HTTP version")]
    InvalidVersion,

    #[error("Invalid status code: {0}")]
    InvalidStatusCode(u16),

    #[error("Invalid method: {0}")]
    InvalidMethod(String),

    #[error("Keep-alive timeout")]
    KeepAliveTimeout,

    #[error("Max requests per connection exceeded")]
    MaxRequestsExceeded,

    #[error("Connection pool exhausted")]
    PoolExhausted,

    #[error("Pool configuration error: {0}")]
    PoolConfig(String),

    #[error("Compression error: {0}")]
    Compression(String),

    #[error("Decompression error: {0}")]
    Decompression(String),

    #[error("Unsupported compression algorithm: {0}")]
    UnsupportedCompression(String),

    #[error("TLS session not found")]
    SessionNotFound,

    #[error("TLS session expired")]
    SessionExpired,

    #[error("0-RTT rejected")]
    ZeroRttRejected,

    #[error("Invalid UTF-8")]
    InvalidUtf8,

    #[error("Invalid JSON")]
    InvalidJson,

    #[error("QUIC error: {0}")]
    Quic(String),

    #[error("HTTP/2 error: {0}")]
    Http2(String),

    #[error("Stream error: {0}")]
    Stream(String),

    #[error("Flow control error")]
    FlowControl,

    #[error("Invalid stream ID")]
    InvalidStreamId,

    #[error("Settings error: {0}")]
    Settings(String),

    #[error("GoAway received: {0}")]
    GoAway(String),

    #[error("Decode error: {0}")]
    Decode(String),

    #[error("Encode error: {0}")]
    Encode(String),

    #[error("Cancel requested")]
    Cancelled,

    #[error("Not implemented: {0}")]
    NotImplemented(String),

    #[error("Internal error: {0}")]
    Internal(String),
}

pub type Result<T> = core::result::Result<T, HttpError>;

impl HttpError {
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            HttpError::Timeout
                | HttpError::ConnectionClosed
                | HttpError::Io(_)
                | HttpError::PoolExhausted
                | HttpError::FlowControl
        )
    }

    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            HttpError::Protocol(_)
                | HttpError::InvalidHeader(_)
                | HttpError::InvalidVersion
                | HttpError::InvalidStatusCode(_)
                | HttpError::GoAway(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_classification() {
        assert!(HttpError::Timeout.is_retryable());
        assert!(HttpError::ConnectionClosed.is_retryable());
        assert!(!HttpError::Protocol("test".into()).is_retryable());
        assert!(HttpError::Protocol("test".into()).is_fatal());
        assert!(!HttpError::Timeout.is_fatal());
    }
}