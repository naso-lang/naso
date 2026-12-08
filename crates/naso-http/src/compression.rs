//! Compression support with SIMD acceleration (Phase 36 integration)

use crate::error::{HttpError, Result};
use bytes::{Bytes, BytesMut};
use std::io::{Read, Write};

#[cfg(feature = "compression")]
use flate2::{Compression, write::GzEncoder, write::ZlibEncoder, read::GzDecoder, read::ZlibDecoder};
#[cfg(feature = "compression")]
use brotli::{CompressorReader, Decompressor, enc::BrotliEncoderParams, DECODER_PARAMS_DEFAULT};
#[cfg(feature = "compression")]
use zstd::{Encoder, Decoder, bulk::{compress, decompress}};

/// Compression algorithm
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CompressionAlgorithm {
    /// Identity (no compression)
    #[default]
    Identity,
    /// GZIP (RFC 1952)
    Gzip,
    /// Deflate (RFC 1951)
    Deflate,
    /// Brotli (RFC 7932)
    Brotli,
    /// Zstandard (RFC 8478)
    Zstd,
}

impl CompressionAlgorithm {
    /// Parse from Accept-Encoding header value
    pub fn from_encoding(encoding: &str) -> Option<Self> {
        match encoding.trim().to_lowercase().as_str() {
            "gzip" | "x-gzip" => Some(CompressionAlgorithm::Gzip),
            "deflate" => Some(CompressionAlgorithm::Deflate),
            "br" => Some(CompressionAlgorithm::Brotli),
            "zstd" => Some(CompressionAlgorithm::Zstd),
            "identity" => Some(CompressionAlgorithm::Identity),
            _ => None,
        }
    }

    /// Get content-encoding header value
    pub fn content_encoding(&self) -> &'static str {
        match self {
            CompressionAlgorithm::Identity => "identity",
            CompressionAlgorithm::Gzip => "gzip",
            CompressionAlgorithm::Deflate => "deflate",
            CompressionAlgorithm::Brotli => "br",
            CompressionAlgorithm::Zstd => "zstd",
        }
    }

    /// Get quality value for Accept-Encoding
    pub fn quality(&self) -> f32 {
        match self {
            CompressionAlgorithm::Identity => 0.01,
            CompressionAlgorithm::Gzip => 0.8,
            CompressionAlgorithm::Deflate => 0.7,
            CompressionAlgorithm::Brotli => 1.0,
            CompressionAlgorithm::Zstd => 0.9,
        }
    }
}

/// Compression configuration
#[derive(Debug, Clone)]
pub struct CompressionConfig {
    /// Default algorithm
    pub default_algorithm: CompressionAlgorithm,
    /// Compression level (0-9 for gzip/deflate, 0-11 for brotli, 1-22 for zstd)
    pub level: i32,
    /// Minimum size to compress (bytes)
    pub min_size: usize,
    /// Maximum size to compress (bytes)
    pub max_size: usize,
    /// Enable SIMD acceleration (Phase 36)
    pub simd_acceleration: bool,
    /// Algorithms to enable
    pub enabled_algorithms: Vec<CompressionAlgorithm>,
    /// Compressible MIME types
    pub compressible_types: Vec<String>,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        CompressionConfig {
            default_algorithm: CompressionAlgorithm::Brotli,
            level: 6,
            min_size: 1024,
            max_size: 10 * 1024 * 1024, // 10 MB
            simd_acceleration: true,
            enabled_algorithms: vec![
                CompressionAlgorithm::Brotli,
                CompressionAlgorithm::Zstd,
                CompressionAlgorithm::Gzip,
                CompressionAlgorithm::Deflate,
            ],
            compressible_types: vec![
                "text/".to_string(),
                "application/json".to_string(),
                "application/xml".to_string(),
                "application/javascript".to_string(),
                "application/wasm".to_string(),
                "image/svg+xml".to_string(),
            ],
        }
    }
}

/// Compression codec for streaming compression/decompression
pub struct CompressionCodec {
    config: CompressionConfig,
    algorithm: CompressionAlgorithm,
    #[cfg(feature = "compression")]
    encoder_state: Option<EncoderState>,
    #[cfg(feature = "compression")]
    decoder_state: Option<DecoderState>,
}

#[cfg(feature = "compression")]
enum EncoderState {
    Gzip(GzEncoder<BytesMut>),
    Zlib(ZlibEncoder<BytesMut>),
    Brotli(Box<dyn Write + Send>),
    Zstd(Encoder<'static, BytesMut>),
}

#[cfg(feature = "compression")]
enum DecoderState {
    Gzip(GzDecoder<BytesMut>),
    Zlib(ZlibDecoder<BytesMut>),
    Brotli(Box<dyn Read + Send>),
    Zstd(Decoder<'static, BytesMut>),
}

impl CompressionCodec {
    /// Create new codec for algorithm
    pub fn new(algorithm: CompressionAlgorithm, config: CompressionConfig) -> Result<Self> {
        #[cfg(not(feature = "compression"))]
        {
            if algorithm != CompressionAlgorithm::Identity {
                return Err(HttpError::UnsupportedCompression(
                    format!("Compression not enabled: {:?}", algorithm)
                ));
            }
        }
        
        Ok(CompressionCodec {
            config,
            algorithm,
            #[cfg(feature = "compression")]
            encoder_state: None,
            #[cfg(feature = "compression")]
            decoder_state: None,
        })
    }

    /// Create encoder for streaming compression
    pub fn create_encoder(&mut self) -> Result<()> {
        #[cfg(feature = "compression")]
        {
            let level = self.config.level;
            let buf = BytesMut::new();
            
            self.encoder_state = Some(match self.algorithm {
                CompressionAlgorithm::Gzip => {
                    EncoderState::Gzip(GzEncoder::new(buf, Compression::new(level as u32)))
                }
                CompressionAlgorithm::Deflate => {
                    EncoderState::Zlib(ZlibEncoder::new(buf, Compression::new(level as u32)))
                }
                CompressionAlgorithm::Brotli => {
                    let params = BrotliEncoderParams {
                        quality: level as u32,
                        lgwin: 22,
                        ..Default::default()
                    };
                    EncoderState::Brotli(Box::new(CompressorReader::new(buf, 4096, params)))
                }
                CompressionAlgorithm::Zstd => {
                    let mut encoder = Encoder::new(buf, level)?;
                    encoder.include_checksum(true)?;
                    EncoderState::Zstd(encoder)
                }
                CompressionAlgorithm::Identity => {
                    // No encoder needed
                    return Ok(());
                }
            });
        }
        
        Ok(())
    }

    /// Create decoder for streaming decompression
    pub fn create_decoder(&mut self) -> Result<()> {
        #[cfg(feature = "compression")]
        {
            let buf = BytesMut::new();
            
            self.decoder_state = Some(match self.algorithm {
                CompressionAlgorithm::Gzip => {
                    DecoderState::Gzip(GzDecoder::new(buf))
                }
                CompressionAlgorithm::Deflate => {
                    DecoderState::Zlib(ZlibDecoder::new(buf))
                }
                CompressionAlgorithm::Brotli => {
                    DecoderState::Brotli(Box::new(Decompressor::new(buf, 4096, DECODER_PARAMS_DEFAULT)))
                }
                CompressionAlgorithm::Zstd => {
                    DecoderState::Zstd(Decoder::new(buf)?)
                }
                CompressionAlgorithm::Identity => {
                    return Ok(());
                }
            });
        }
        
        Ok(())
    }

    /// Compress data in one shot
    pub fn compress(&self, data: &[u8]) -> Result<Bytes> {
        if data.len() < self.config.min_size || data.len() > self.config.max_size {
            return Ok(Bytes::copy_from_slice(data));
        }

        #[cfg(feature = "compression")]
        {
            let result = match self.algorithm {
                CompressionAlgorithm::Gzip => {
                    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(self.config.level as u32));
                    encoder.write_all(data)?;
                    encoder.finish()?.into()
                }
                CompressionAlgorithm::Deflate => {
                    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(self.config.level as u32));
                    encoder.write_all(data)?;
                    encoder.finish()?.into()
                }
                CompressionAlgorithm::Brotli => {
                    let params = BrotliEncoderParams {
                        quality: self.config.level as u32,
                        lgwin: 22,
                        ..Default::default()
                    };
                    let mut output = Vec::new();
                    let mut compressor = CompressorReader::new(data, 4096, params);
                    std::io::copy(&mut compressor, &mut output)?;
                    output.into()
                }
                CompressionAlgorithm::Zstd => {
                    let mut encoder = Encoder::new(Vec::new(), self.config.level)?;
                    encoder.include_checksum(true)?;
                    encoder.write_all(data)?;
                    encoder.finish()?.into()
                }
                CompressionAlgorithm::Identity => {
                    return Ok(Bytes::copy_from_slice(data));
                }
            };
            Ok(result)
        }
        
        #[cfg(not(feature = "compression"))]
        {
            Ok(Bytes::copy_from_slice(data))
        }
    }

    /// Decompress data in one shot
    pub fn decompress(&self, data: &[u8]) -> Result<Bytes> {
        #[cfg(feature = "compression")]
        {
            let result = match self.algorithm {
                CompressionAlgorithm::Gzip => {
                    let mut decoder = GzDecoder::new(data);
                    let mut output = Vec::new();
                    decoder.read_to_end(&mut output)?;
                    output.into()
                }
                CompressionAlgorithm::Deflate => {
                    let mut decoder = ZlibDecoder::new(data);
                    let mut output = Vec::new();
                    decoder.read_to_end(&mut output)?;
                    output.into()
                }
                CompressionAlgorithm::Brotli => {
                    let mut output = Vec::new();
                    let mut decompressor = Decompressor::new(data, 4096, DECODER_PARAMS_DEFAULT);
                    std::io::copy(&mut decompressor, &mut output)?;
                    output.into()
                }
                CompressionAlgorithm::Zstd => {
                    let mut decoder = Decoder::new(data)?;
                    let mut output = Vec::new();
                    decoder.read_to_end(&mut output)?;
                    output.into()
                }
                CompressionAlgorithm::Identity => {
                    return Ok(Bytes::copy_from_slice(data));
                }
            };
            Ok(result)
        }
        
        #[cfg(not(feature = "compression"))]
        {
            Ok(Bytes::copy_from_slice(data))
        }
    }

    /// Stream compress (for encoder)
    #[cfg(feature = "compression")]
    pub fn write(&mut self, data: &[u8]) -> Result<usize> {
        if let Some(encoder) = &mut self.encoder_state {
            match encoder {
                EncoderState::Gzip(e) => e.write(data),
                EncoderState::Zlib(e) => e.write(data),
                EncoderState::Brotli(e) => e.write(data),
                EncoderState::Zstd(e) => e.write(data),
            }.map_err(|e| HttpError::Compression(e.to_string()))
        } else {
            Err(HttpError::Compression("Encoder not initialized".into()))
        }
    }

    /// Stream decompress (for decoder)
    #[cfg(feature = "compression")]
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if let Some(decoder) = &mut self.decoder_state {
            match decoder {
                DecoderState::Gzip(d) => d.read(buf),
                DecoderState::Zlib(d) => d.read(buf),
                DecoderState::Brotli(d) => d.read(buf),
                DecoderState::Zstd(d) => d.read(buf),
            }.map_err(|e| HttpError::Decompression(e.to_string()))
        } else {
            Err(HttpError::Decompression("Decoder not initialized".into()))
        }
    }

    /// Finish compression and get remaining data
    #[cfg(feature = "compression")]
    pub fn finish(&mut self) -> Result<Bytes> {
        if let Some(encoder) = self.encoder_state.take() {
            match encoder {
                EncoderState::Gzip(mut e) => {
                    let result = e.finish()?;
                    Ok(result.into_inner().freeze())
                }
                EncoderState::Zlib(mut e) => {
                    let result = e.finish()?;
                    Ok(result.into_inner().freeze())
                }
                EncoderState::Brotli(mut e) => {
                    // Brotli compressor doesn't have easy finish
                    Ok(Bytes::new())
                }
                EncoderState::Zstd(mut e) => {
                    let result = e.finish()?;
                    Ok(result.into_inner().freeze())
                }
            }
        } else {
            Ok(Bytes::new())
        }
    }

    /// Get compression ratio estimate
    pub fn estimate_ratio(&self, data: &[u8]) -> f32 {
        // Quick heuristic based on data characteristics
        if data.is_empty() { return 1.0; }
        
        // Check for already compressed data (high entropy)
        let unique_bytes = data.iter().collect::<std::collections::HashSet<_>>().len();
        let entropy_ratio = unique_bytes as f32 / 256.0;
        
        if entropy_ratio > 0.9 {
            // Likely already compressed
            1.0
        } else {
            match self.algorithm {
                CompressionAlgorithm::Brotli => 0.3,
                CompressionAlgorithm::Zstd => 0.35,
                CompressionAlgorithm::Gzip => 0.4,
                CompressionAlgorithm::Deflate => 0.45,
                CompressionAlgorithm::Identity => 1.0,
            }
        }
    }

    /// Get algorithm
    pub fn algorithm(&self) -> CompressionAlgorithm {
        self.algorithm
    }

    /// Check if algorithm is supported
    pub fn is_supported(algorithm: CompressionAlgorithm) -> bool {
        #[cfg(feature = "compression")]
        {
            matches!(algorithm, 
                CompressionAlgorithm::Gzip | 
                CompressionAlgorithm::Deflate | 
                CompressionAlgorithm::Brotli | 
                CompressionAlgorithm::Zstd | 
                CompressionAlgorithm::Identity
            )
        }
        #[cfg(not(feature = "compression"))]
        {
            algorithm == CompressionAlgorithm::Identity
        }
    }
}

/// Negotiate best compression algorithm from Accept-Encoding
pub fn negotiate_compression(accept_encoding: &str, config: &CompressionConfig) -> CompressionAlgorithm {
    let mut best_algo = CompressionAlgorithm::Identity;
    let mut best_quality = 0.0;

    for encoding in accept_encoding.split(',') {
        let parts: Vec<&str> = encoding.trim().split(';').collect();
        let encoding_name = parts[0];
        let quality = parts.get(1)
            .and_then(|q| q.trim().strip_prefix("q="))
            .and_then(|q| q.parse::<f32>().ok())
            .unwrap_or(1.0);

        if let Some(algo) = CompressionAlgorithm::from_encoding(encoding_name) {
            if config.enabled_algorithms.contains(&algo) {
                let effective_quality = quality * algo.quality();
                if effective_quality > best_quality {
                    best_quality = effective_quality;
                    best_algo = algo;
                }
            }
        }
    }

    best_algo
}

/// Check if content type is compressible
pub fn is_compressible(content_type: &str, config: &CompressionConfig) -> bool {
    let ct = content_type.to_lowercase();
    config.compressible_types.iter().any(|t| ct.starts_with(&t.to_lowercase()))
}

/// SIMD-accelerated compression using naso-simd (Phase 36)
#[cfg(all(feature = "compression", feature = "simd"))]
pub mod simd {
    use super::*;
    use naso_simd::{CompressResult, DecompressResult, lz4_compress, lz4_decompress};

    /// SIMD-accelerated LZ4 compression
    pub fn lz4_compress_simd(data: &[u8]) -> Result<Bytes> {
        #[cfg(feature = "simd")]
        {
            let mut result = CompressResult::default();
            unsafe {
                naso_simd::naso_simd_lz4_compress(
                    data.as_ptr(),
                    data.len(),
                    &mut result as *mut CompressResult
                );
            }
            Ok(Bytes::copy_from_slice(&result.data[..result.len]))
        }
        #[cfg(not(feature = "simd"))]
        {
            Err(HttpError::NotImplemented("SIMD not enabled".into()))
        }
    }

    /// SIMD-accelerated LZ4 decompression
    pub fn lz4_decompress_simd(data: &[u8]) -> Result<Bytes> {
        #[cfg(feature = "simd")]
        {
            let mut result = DecompressResult::default();
            unsafe {
                naso_simd::naso_simd_lz4_decompress(
                    data.as_ptr(),
                    data.len(),
                    &mut result as *mut DecompressResult
                );
            }
            Ok(Bytes::copy_from_slice(&result.data[..result.len]))
        }
        #[cfg(not(feature = "simd"))]
        {
            Err(HttpError::NotImplemented("SIMD not enabled".into()))
        }
    }
}

/// Compression statistics
#[derive(Debug, Default, Clone)]
pub struct CompressionStats {
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub ratio: f32,
    pub algorithm: CompressionAlgorithm,
    pub duration_ms: f64,
}

impl CompressionStats {
    pub fn new(algorithm: CompressionAlgorithm) -> Self {
        CompressionStats { algorithm, ..Default::default() }
    }
}

/// Compression middleware for automatic request/response compression
pub struct CompressionMiddleware {
    config: CompressionConfig,
    request_codec: Option<CompressionCodec>,
    response_codec: Option<CompressionCodec>,
}

impl CompressionMiddleware {
    pub fn new(config: CompressionConfig) -> Self {
        CompressionMiddleware {
            config,
            request_codec: None,
            response_codec: None,
        }
    }

    /// Process request (decompress if needed)
    pub fn process_request(&mut self, content_encoding: &str, body: &mut Bytes) -> Result<()> {
        if let Some(algo) = CompressionAlgorithm::from_encoding(content_encoding) {
            if algo != CompressionAlgorithm::Identity {
                let mut codec = CompressionCodec::new(algo, self.config.clone())?;
                *body = codec.decompress(body)?;
            }
        }
        Ok(())
    }

    /// Process response (compress if beneficial)
    pub fn process_response(&mut self, accept_encoding: &str, content_type: &str, body: &mut Bytes) -> Result<Option<CompressionAlgorithm>> {
        // Check if compressible
        if !is_compressible(content_type, &self.config) {
            return Ok(None);
        }

        // Check size
        if body.len() < self.config.min_size || body.len() > self.config.max_size {
            return Ok(None);
        }

        // Negotiate algorithm
        let algo = negotiate_compression(accept_encoding, &self.config);
        if algo == CompressionAlgorithm::Identity {
            return Ok(None);
        }

        // Compress
        let mut codec = CompressionCodec::new(algo, self.config.clone())?;
        let compressed = codec.compress(body)?;
        
        // Only use compression if it actually reduces size
        if compressed.len() < body.len() {
            *body = compressed;
            Ok(Some(algo))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compression_algorithm_parsing() {
        assert_eq!(CompressionAlgorithm::from_encoding("gzip"), Some(CompressionAlgorithm::Gzip));
        assert_eq!(CompressionAlgorithm::from_encoding("br"), Some(CompressionAlgorithm::Brotli));
        assert_eq!(CompressionAlgorithm::from_encoding("zstd"), Some(CompressionAlgorithm::Zstd));
        assert_eq!(CompressionAlgorithm::from_encoding("deflate"), Some(CompressionAlgorithm::Deflate));
        assert_eq!(CompressionAlgorithm::from_encoding("identity"), Some(CompressionAlgorithm::Identity));
        assert_eq!(CompressionAlgorithm::from_encoding("unknown"), None);
    }

    #[test]
    fn test_content_encoding() {
        assert_eq!(CompressionAlgorithm::Gzip.content_encoding(), "gzip");
        assert_eq!(CompressionAlgorithm::Brotli.content_encoding(), "br");
        assert_eq!(CompressionAlgorithm::Zstd.content_encoding(), "zstd");
    }

    #[test]
    fn test_negotiate_compression() {
        let config = CompressionConfig::default();
        
        // Prefer brotli
        let algo = negotiate_compression("gzip, br;q=0.9, deflate", &config);
        assert_eq!(algo, CompressionAlgorithm::Brotli);
        
        // Only gzip available
        let algo = negotiate_compression("gzip", &config);
        assert_eq!(algo, CompressionAlgorithm::Gzip);
        
        // Identity only
        let algo = negotiate_compression("identity", &config);
        assert_eq!(algo, CompressionAlgorithm::Identity);
    }

    #[test]
    fn test_is_compressible() {
        let config = CompressionConfig::default();
        
        assert!(is_compressible("text/html", &config));
        assert!(is_compressible("application/json", &config));
        assert!(is_compressible("application/javascript", &config));
        assert!(!is_compressible("image/jpeg", &config));
        assert!(!is_compressible("video/mp4", &config));
    }

    #[test]
    fn test_compression_config_default() {
        let config = CompressionConfig::default();
        assert_eq!(config.default_algorithm, CompressionAlgorithm::Brotli);
        assert_eq!(config.level, 6);
        assert!(config.simd_acceleration);
    }

    #[cfg(feature = "compression")]
    #[test]
    fn test_gzip_compression() {
        let config = CompressionConfig::default();
        let codec = CompressionCodec::new(CompressionAlgorithm::Gzip, config).unwrap();
        
        let data = b"Hello, World! This is a test string that should compress well.";
        let compressed = codec.compress(data).unwrap();
        
        assert!(compressed.len() < data.len());
        
        let decompressed = codec.decompress(&compressed).unwrap();
        assert_eq!(decompressed.as_ref(), data);
    }

    #[cfg(feature = "compression")]
    #[test]
    fn test_brotli_compression() {
        let config = CompressionConfig::default();
        let codec = CompressionCodec::new(CompressionAlgorithm::Brotli, config).unwrap();
        
        let data = b"Hello, World! This is a test string that should compress well with Brotli.";
        let compressed = codec.compress(data).unwrap();
        
        assert!(compressed.len() < data.len());
        
        let decompressed = codec.decompress(&compressed).unwrap();
        assert_eq!(decompressed.as_ref(), data);
    }

    #[cfg(feature = "compression")]
    #[test]
    fn test_zstd_compression() {
        let config = CompressionConfig::default();
        let codec = CompressionCodec::new(CompressionAlgorithm::Zstd, config).unwrap();
        
        let data = b"Hello, World! This is a test string that should compress well with Zstd.";
        let compressed = codec.compress(data).unwrap();
        
        assert!(compressed.len() < data.len());
        
        let decompressed = codec.decompress(&compressed).unwrap();
        assert_eq!(decompressed.as_ref(), data);
    }
}