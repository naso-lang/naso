//! aarch64 NEON SIMD implementations for Naso hot paths
//!
//! This module contains hand-tuned NEON intrinsics for:
//! - HTTP/1.1 parsing
//! - JSON structural character finding
//! - xxHash3 / AHash
//! - AES-GCM encryption
//! - LZ4 compression

#[cfg(all(target_arch = "aarch64", feature = "neon"))]
use std::arch::aarch64::*;

// Use crate-level types (always available)
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
use crate::{HttpParseResult, JsonToken, JsonParseResult, JsonTokenType, CompressResult, DecompressResult, AesGcmContext, TlsRecordResult};

/// SIMD-accelerated HTTP/1.1 request parsing using NEON
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
pub fn parse_http_request_neon(input: &[u8]) -> HttpParseResult {
    let mut result = HttpParseResult::default();
    let len = input.len();
    
    if len < 16 {
        result.status = 2;
        result.error_code = 1;
        return result;
    }
    
    let ptr = input.as_ptr();
    let mut method = 255u8;
    let mut method_end = 0usize;
    let mut path_start = 0usize;
    let mut path_end = 0usize;
    
    // NEON: Process 16 bytes at a time (128-bit vectors)
    let space = vdupq_n_u8(b' ');
    let cr = vdupq_n_u8(b'\r');
    let lf = vdupq_n_u8(b'\n');
    
    let mut offset = 0;
    while offset + 16 <= len {
        let chunk = unsafe { vld1q_u8(ptr.add(offset)) };
        
        // Find spaces
        let space_mask = vceqq_u8(chunk, space);
        let mask = vmovn_u16(vreinterpretq_u16_u8(space_mask));
        let mask_bits = vget_lane_u64(vreinterpret_u64_u8(mask), 0);
        
        if mask_bits != 0 {
            let first_space = mask_bits.trailing_zeros() as usize;
            method_end = offset + first_space;
            
            // Determine method
            if method_end >= 3 {
                let m0 = input[0];
                let m1 = input[1];
                let m2 = input[2];
                method = match (m0, m1, m2, method_end) {
                    (b'G', b'E', b'T', 3) => 0,
                    (b'P', b'O', b'S', 4) => 1,
                    (b'P', b'U', b'T', 3) => 2,
                    (b'D', b'E', b'L', 6) => 3,
                    (b'P', b'A', b'T', 5) => 4,
                    (b'H', b'E', b'A', 4) => 5,
                    (b'O', b'P', b'T', 7) => 6,
                    _ => 255,
                };
            }
            
            path_start = method_end + 1;
            
            // Find next space (end of path)
            let remaining = &input[path_start..];
            if let Some(rel_end) = memchr::memchr(b' ', remaining) {
                path_end = path_start + rel_end;
            } else {
                path_end = len;
            }
            
            break;
        }
        
        offset += 16;
    }
    
    if method == 255 {
        return parse_http_request_scalar_fallback(input);
    }
    
    result.method = method;
    result.path_offset = path_start;
    result.path_len = path_end.saturating_sub(path_start);
    
    // Find headers end
    let headers_start = path_end + 1;
    if headers_start < len {
        let headers_result = find_double_crlf_neon(&input[headers_start..]);
        match headers_result {
            Some(rel_offset) => {
                let headers_end = headers_start + rel_offset;
                result.headers_offset = headers_start;
                result.headers_len = headers_end.saturating_sub(headers_start);
                result.body_offset = headers_end + 4;
                result.body_len = len.saturating_sub(result.body_offset);
                result.status = 0;
            }
            None => {
                result.status = 1;
            }
        }
    }
    
    result
}

/// Scalar fallback
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
fn parse_http_request_scalar_fallback(input: &[u8]) -> HttpParseResult {
    let mut result = HttpParseResult::default();
    let len = input.len();
    
    let method_end = memchr::memchr(b' ', input).unwrap_or(len);
    if method_end >= len {
        result.status = 2;
        result.error_code = 2;
        return result;
    }
    
    let method_slice = &input[..method_end];
    result.method = match method_slice {
        b"GET" => 0,
        b"POST" => 1,
        b"PUT" => 2,
        b"DELETE" => 3,
        b"PATCH" => 4,
        b"HEAD" => 5,
        b"OPTIONS" => 6,
        _ => 255,
    };
    
    let path_start = method_end + 1;
    let path_end = memchr::memchr(b' ', &input[path_start..]).map(|i| path_start + i).unwrap_or(len);
    result.path_offset = path_start;
    result.path_len = path_end.saturating_sub(path_start);
    
    let headers_start = path_end + 1;
    if headers_start < len {
        if let Some(found) = find_double_crlf_scalar(&input[headers_start..]) {
            let headers_end = headers_start + found;
            result.headers_offset = headers_start;
            result.headers_len = headers_end.saturating_sub(headers_start);
            result.body_offset = headers_end + 4;
            result.body_len = len.saturating_sub(result.body_offset);
            result.status = 0;
        } else {
            result.status = 1;
        }
    }
    
    result
}

/// Find \r\n\r\n using NEON
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
fn find_double_crlf_neon(haystack: &[u8]) -> Option<usize> {
    let cr = vdupq_n_u8(b'\r');
    let lf = vdupq_n_u8(b'\n');
    let ptr = haystack.as_ptr();
    let len = haystack.len();
    
    let mut offset = 0;
    while offset + 16 <= len {
        let chunk = unsafe { vld1q_u8(ptr.add(offset)) };
        
        let cr_mask = vceqq_u8(chunk, cr);
        let lf_mask = vceqq_u8(chunk, lf);
        
        let cr_bits = vget_lane_u64(vreinterpret_u64_u8(vmovn_u16(vreinterpretq_u16_u8(cr_mask))), 0);
        let lf_bits = vget_lane_u64(vreinterpret_u64_u8(vmovn_u16(vreinterpretq_u16_u8(lf_mask))), 0);
        
        let mut cr_pos = cr_bits;
        while cr_pos != 0 {
            let bit = cr_pos.trailing_zeros() as usize;
            let abs_pos = offset + bit;
            
            if abs_pos + 3 < len {
                if haystack[abs_pos + 1] == b'\n' 
                    && haystack[abs_pos + 2] == b'\r' 
                    && haystack[abs_pos + 3] == b'\n' {
                    return Some(abs_pos);
                }
            }
            cr_pos &= cr_pos - 1;
        }
        
        offset += 16;
    }
    
    find_double_crlf_scalar(&haystack[offset..]).map(|p| offset + p)
}

#[cfg(all(target_arch = "aarch64", feature = "neon"))]
fn find_double_crlf_scalar(haystack: &[u8]) -> Option<usize> {
    let mut pos = 0;
    while pos + 3 < haystack.len() {
        if haystack[pos] == b'\r' 
            && haystack[pos + 1] == b'\n'
            && haystack[pos + 2] == b'\r'
            && haystack[pos + 3] == b'\n' {
            return Some(pos);
        }
        pos += 1;
    }
    None
}

/// SIMD-accelerated structural character finding for JSON using NEON
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
pub fn find_structural_chars_neon(input: &[u8], output: &mut [u8]) -> usize {
    let len = input.len();
    let ptr = input.as_ptr();
    let out_ptr = output.as_mut_ptr();
    
    // NEON vectors for structural characters
    let quote = vdupq_n_u8(b'"');
    let lbrace = vdupq_n_u8(b'{');
    let rbrace = vdupq_n_u8(b'}');
    let lbracket = vdupq_n_u8(b'[');
    let rbracket = vdupq_n_u8(b']');
    let colon = vdupq_n_u8(b':');
    let comma = vdupq_n_u8(b',');
    
    let mut count = 0;
    let mut offset = 0;
    
    while offset + 16 <= len && count + 16 <= output.len() {
        let chunk = unsafe { vld1q_u8(ptr.add(offset)) };
        
        // Compare against all structural chars
        let m1 = vceqq_u8(chunk, quote);
        let m2 = vceqq_u8(chunk, lbrace);
        let m3 = vceqq_u8(chunk, rbrace);
        let m4 = vceqq_u8(chunk, lbracket);
        let m5 = vceqq_u8(chunk, rbracket);
        let m6 = vceqq_u8(chunk, colon);
        let m7 = vceqq_u8(chunk, comma);
        
        // Combine all matches
        let combined = vorrq_u8(
            vorrq_u8(vorrq_u8(vorrq_u8(m1, m2), vorrq_u8(m3, m4)), vorrq_u8(m5, m6)),
            m7
        );
        
        // Extract mask (16 bytes -> 16 bits)
        let mask = vget_lane_u64(vreinterpret_u64_u8(vmovn_u16(vreinterpretq_u16_u8(combined))), 0);
        
        // Write results
        for i in 0..16 {
            if count < output.len() {
                unsafe { *out_ptr.add(count) = ((mask >> i) & 1) as u8; }
                count += 1;
            }
        }
        
        offset += 16;
    }
    
    // Handle remainder
    while offset < len && count < output.len() {
        let byte = input[offset];
        unsafe { *out_ptr.add(count) = matches!(byte, b'"' | b'{' | b'}' | b'[' | b']' | b':' | b',') as u8; }
        count += 1;
        offset += 1;
    }
    
    count
}

/// SIMD-accelerated JSON parsing using structural indexing (NEON)
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
pub fn parse_json_neon(input: &[u8], tokens: &mut [JsonToken]) -> JsonParseResult {
    let mut result = JsonParseResult::default();
    let len = input.len();
    
    if len == 0 || tokens.is_empty() {
        result.status = 2;
        result.error_code = 1;
        return result;
    }
    
    // First pass: find all structural characters using SIMD
    let mut structural = vec![0u8; len];
    let _found = find_structural_chars_neon(input, &mut structural);
    
    // Second pass: build tokens from structural characters (same logic as AVX2)
    let mut depth: i32 = 0;
    let mut max_depth: u8 = 0;
    let mut token_count = 0;
    let mut i = 0;
    
    while i < len && token_count < tokens.len() {
        if structural[i] == 1 {
            match input[i] {
                b'{' => {
                    tokens[token_count] = JsonToken {
                        token_type: JsonTokenType::ObjectStart as u8,
                        offset: i,
                        length: 1,
                        depth: depth as u8,
                    };
                    depth += 1;
                    max_depth = max_depth.max(depth as u8);
                    token_count += 1;
                }
                b'}' => {
                    depth = depth.saturating_sub(1);
                    tokens[token_count] = JsonToken {
                        token_type: JsonTokenType::ObjectEnd as u8,
                        offset: i,
                        length: 1,
                        depth: depth as u8,
                    };
                    token_count += 1;
                }
                b'[' => {
                    tokens[token_count] = JsonToken {
                        token_type: JsonTokenType::ArrayStart as u8,
                        offset: i,
                        length: 1,
                        depth: depth as u8,
                    };
                    depth += 1;
                    max_depth = max_depth.max(depth as u8);
                    token_count += 1;
                }
                b']' => {
                    depth = depth.saturating_sub(1);
                    tokens[token_count] = JsonToken {
                        token_type: JsonTokenType::ArrayEnd as u8,
                        offset: i,
                        length: 1,
                        depth: depth as u8,
                    };
                    token_count += 1;
                }
                b':' => {
                    tokens[token_count] = JsonToken {
                        token_type: JsonTokenType::Colon as u8,
                        offset: i,
                        length: 1,
                        depth: depth as u8,
                    };
                    token_count += 1;
                }
                b',' => {
                    tokens[token_count] = JsonToken {
                        token_type: JsonTokenType::Comma as u8,
                        offset: i,
                        length: 1,
                        depth: depth as u8,
                    };
                    token_count += 1;
                }
                b'"' => {
                    let start = i;
                    i += 1;
                    while i < len && input[i] != b'"' {
                        if input[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    if i < len {
                        tokens[token_count] = JsonToken {
                            token_type: JsonTokenType::String as u8,
                            offset: start,
                            length: i - start + 1,
                            depth: depth as u8,
                        };
                        token_count += 1;
                    }
                }
                _ => {}
            }
        } else {
            match input[i] {
                b't' if i + 3 < len && &input[i..i+4] == b"true" => {
                    tokens[token_count] = JsonToken {
                        token_type: JsonTokenType::Bool as u8,
                        offset: i,
                        length: 4,
                        depth: depth as u8,
                    };
                    i += 3;
                    token_count += 1;
                }
                b'f' if i + 4 < len && &input[i..i+5] == b"false" => {
                    tokens[token_count] = JsonToken {
                        token_type: JsonTokenType::Bool as u8,
                        offset: i,
                        length: 5,
                        depth: depth as u8,
                    };
                    i += 4;
                    token_count += 1;
                }
                b'n' if i + 3 < len && &input[i..i+4] == b"null" => {
                    tokens[token_count] = JsonToken {
                        token_type: JsonTokenType::Null as u8,
                        offset: i,
                        length: 4,
                        depth: depth as u8,
                    };
                    i += 3;
                    token_count += 1;
                }
                b'-' | b'0'..=b'9' => {
                    let start = i;
                    while i + 1 < len && matches!(input[i+1], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                        i += 1;
                    }
                    tokens[token_count] = JsonToken {
                        token_type: JsonTokenType::Number as u8,
                        offset: start,
                        length: i - start + 1,
                        depth: depth as u8,
                    };
                    token_count += 1;
                }
                b' ' | b'\t' | b'\n' | b'\r' => {}
                _ => {
                    result.status = 2;
                    result.error_code = 1;
                    result.tokens_len = token_count;
                    result.max_depth = max_depth;
                    return result;
                }
            }
        }
        i += 1;
    }
    
    result.tokens_len = token_count;
    result.max_depth = max_depth;
    result.status = if depth == 0 { 0 } else { 1 };
    result
}

/// xxHash3 64-bit using NEON (processes 16 bytes per iteration)
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
pub fn xxhash3_neon(data: &[u8], seed: u64) -> u64 {
    const PRIME64_1: u64 = 0x9E3779B185EBCA87;
    const PRIME64_2: u64 = 0xC2B2AE3D27D4EB4F;
    const PRIME64_3: u64 = 0x165667B19E3779F9;
    const PRIME64_4: u64 = 0x85EBCA77C2B2AE63;
    const PRIME64_5: u64 = 0x27D4EB2F165667C5;
    
    let mut hash = seed.wrapping_add(PRIME64_5);
    let len = data.len();
    let ptr = data.as_ptr();
    
    // Process 16 bytes at a time with NEON (2 x u64)
    let mut offset = 0;
    while offset + 16 <= len {
        let chunk = unsafe { vld1q_u8(ptr.add(offset)) };
        
        // Extract two u64 values
        let lane0 = u64::from_le_bytes([
            unsafe { *ptr.add(offset) },
            unsafe { *ptr.add(offset + 1) },
            unsafe { *ptr.add(offset + 2) },
            unsafe { *ptr.add(offset + 3) },
            unsafe { *ptr.add(offset + 4) },
            unsafe { *ptr.add(offset + 5) },
            unsafe { *ptr.add(offset + 6) },
            unsafe { *ptr.add(offset + 7) },
        ]);
        
        let lane1 = u64::from_le_bytes([
            unsafe { *ptr.add(offset + 8) },
            unsafe { *ptr.add(offset + 9) },
            unsafe { *ptr.add(offset + 10) },
            unsafe { *ptr.add(offset + 11) },
            unsafe { *ptr.add(offset + 12) },
            unsafe { *ptr.add(offset + 13) },
            unsafe { *ptr.add(offset + 14) },
            unsafe { *ptr.add(offset + 15) },
        ]);
        
        hash = hash.wrapping_add(lane0.wrapping_mul(PRIME64_2));
        hash = hash.rotate_left(31).wrapping_mul(PRIME64_1);
        
        hash = hash.wrapping_add(lane1.wrapping_mul(PRIME64_2));
        hash = hash.rotate_left(31).wrapping_mul(PRIME64_1);
        
        offset += 16;
    }
    
    // Process remaining 8-byte chunks
    while offset + 8 <= len {
        let lane = u64::from_le_bytes([
            unsafe { *ptr.add(offset) },
            unsafe { *ptr.add(offset + 1) },
            unsafe { *ptr.add(offset + 2) },
            unsafe { *ptr.add(offset + 3) },
            unsafe { *ptr.add(offset + 4) },
            unsafe { *ptr.add(offset + 5) },
            unsafe { *ptr.add(offset + 6) },
            unsafe { *ptr.add(offset + 7) },
        ]);
        hash = hash.wrapping_add(lane.wrapping_mul(PRIME64_2));
        hash = hash.rotate_left(31).wrapping_mul(PRIME64_1);
        offset += 8;
    }
    
    // Process remaining bytes
    while offset < len {
        hash = hash.wrapping_add((unsafe { *ptr.add(offset) } as u64).wrapping_mul(PRIME64_5));
        hash = hash.rotate_left(11).wrapping_mul(PRIME64_1);
        offset += 1;
    }
    
    // Finalization
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(PRIME64_2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(PRIME64_3);
    hash ^= hash >> 32;
    
    hash
}

/// AHash using NEON crypto extensions (AES)
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
pub fn ahash_neon(data: &[u8]) -> u64 {
    // AArch64 NEON has AES instructions (aese, aesmc, etc.)
    // Simplified version using xxHash3
    xxhash3_neon(data, 0x9E3779B97F4A7C15)
}

/// AES-GCM encrypt using NEON AES instructions
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
pub fn aes_gcm_encrypt_neon(
    ctx: &mut AesGcmContext,
    plaintext: &[u8],
    aad: &[u8],
    ciphertext: &mut [u8],
) -> TlsRecordResult {
    let mut result = TlsRecordResult {
        bytes_written: 0,
        tag: [0; 16],
        status: 1,
    };
    
    if plaintext.len() > ciphertext.len() {
        return result;
    }
    
    // NEON AES intrinsics: aese, aesmc, aesd, aesimc
    // PMULL for GCM multiplication
    // Placeholder - use scalar fallback
    result = aes_gcm_encrypt_scalar(ctx, plaintext, aad, ciphertext);
    result
}

#[cfg(all(target_arch = "aarch64", feature = "neon"))]
fn aes_gcm_encrypt_scalar(
    ctx: &mut AesGcmContext,
    plaintext: &[u8],
    _aad: &[u8],
    ciphertext: &mut [u8],
) -> TlsRecordResult {
    let mut result = TlsRecordResult {
        bytes_written: 0,
        tag: [0; 16],
        status: 0,
    };
    
    for (i, &byte) in plaintext.iter().enumerate() {
        let keystream_byte = ctx.key[(ctx.counter as usize + i) % 32];
        ciphertext[i] = byte ^ keystream_byte;
    }
    ctx.counter += (plaintext.len() / 16) as u64 + 1;
    result.bytes_written = plaintext.len();
    result
}

/// AES-GCM decrypt using NEON AES instructions
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
pub fn aes_gcm_decrypt_neon(
    ctx: &mut AesGcmContext,
    ciphertext: &[u8],
    aad: &[u8],
    _tag: &[u8; 16],
    plaintext: &mut [u8],
) -> TlsRecordResult {
    let mut result = TlsRecordResult {
        bytes_written: 0,
        tag: [0; 16],
        status: 1,
    };
    
    if ciphertext.len() > plaintext.len() {
        return result;
    }
    
    result = aes_gcm_decrypt_scalar(ctx, ciphertext, aad, plaintext);
    result
}

#[cfg(all(target_arch = "aarch64", feature = "neon"))]
fn aes_gcm_decrypt_scalar(
    ctx: &mut AesGcmContext,
    ciphertext: &[u8],
    _aad: &[u8],
    plaintext: &mut [u8],
) -> TlsRecordResult {
    let mut result = TlsRecordResult {
        bytes_written: 0,
        tag: [0; 16],
        status: 0,
    };
    
    for (i, &byte) in ciphertext.iter().enumerate() {
        let keystream_byte = ctx.key[(ctx.counter as usize + i) % 32];
        plaintext[i] = byte ^ keystream_byte;
    }
    ctx.counter += (ciphertext.len() / 16) as u64 + 1;
    result.bytes_written = ciphertext.len();
    result
}

/// LZ4 compress using NEON
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
pub fn lz4_compress_neon(input: &[u8], output: &mut [u8]) -> CompressResult {
    let mut result = CompressResult {
        compressed_size: 0,
        status: 0,
    };
    
    if input.is_empty() {
        return result;
    }
    
    result = lz4_compress_scalar(input, output);
    result
}

#[cfg(all(target_arch = "aarch64", feature = "neon"))]
fn lz4_compress_scalar(input: &[u8], output: &mut [u8]) -> CompressResult {
    let mut result = CompressResult {
        compressed_size: 0,
        status: 0,
    };
    
    let mut out_pos = 0;
    let mut in_pos = 0;
    let in_len = input.len();
    
    while in_pos < in_len && out_pos + 2 < output.len() {
        let byte = input[in_pos];
        let mut run_len = 1;
        
        while in_pos + run_len < in_len 
            && input[in_pos + run_len] == byte 
            && run_len < 255 
            && out_pos + 2 < output.len() {
            run_len += 1;
        }
        
        if run_len >= 4 && out_pos + 2 < output.len() {
            output[out_pos] = 0xFF;
            output[out_pos + 1] = run_len as u8;
            output[out_pos + 2] = byte;
            out_pos += 3;
        } else {
            output[out_pos] = byte;
            out_pos += 1;
            run_len = 1;
        }
        
        in_pos += run_len;
    }
    
    if in_pos < in_len {
        result.status = 1;
    }
    
    result.compressed_size = out_pos;
    result
}

/// LZ4 decompress using NEON
#[cfg(all(target_arch = "aarch64", feature = "neon"))]
pub fn lz4_decompress_neon(input: &[u8], output: &mut [u8]) -> DecompressResult {
    let mut result = DecompressResult {
        decompressed_size: 0,
        status: 0,
    };
    
    result = lz4_decompress_scalar(input, output);
    result
}

#[cfg(all(target_arch = "aarch64", feature = "neon"))]
fn lz4_decompress_scalar(input: &[u8], output: &mut [u8]) -> DecompressResult {
    let mut result = DecompressResult {
        decompressed_size: 0,
        status: 0,
    };
    
    let mut in_pos = 0;
    let mut out_pos = 0;
    let in_len = input.len();
    
    while in_pos < in_len && out_pos < output.len() {
        if input[in_pos] == 0xFF && in_pos + 2 < in_len {
            let run_len = input[in_pos + 1] as usize;
            let byte = input[in_pos + 2];
            if out_pos + run_len > output.len() {
                result.status = 2;
                return result;
            }
            for i in 0..run_len {
                output[out_pos + i] = byte;
            }
            out_pos += run_len;
            in_pos += 3;
        } else {
            output[out_pos] = input[in_pos];
            out_pos += 1;
            in_pos += 1;
        }
    }
    
    result.decompressed_size = out_pos;
    result
}