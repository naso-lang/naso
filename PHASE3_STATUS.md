# Phase 3 Async Benchmark - Status Report (COMPLETE ✅)

## Summary

**Phase 3 Status: COMPLETE**

The async benchmark is now working and achieving **2,350 req/s** on gVisor using the mio/epoll backend.

## Final Benchmark Results

| Server | Req/s | Latency (avg) | Ratio vs Rust |
|--------|-------|---------------|---------------|
| **Naso Async (mio)** | **2,350** | **35ms** | 3.3× slower |
| **Rust Tokio (async)** | **7,743** | **3ms** | baseline |
| Naso Sync (fixed) | 727 | 136ms | 10.7× slower |

## What Was Fixed

### Async Completion Mechanism (Root Cause)
The mio backend had two conflicting completion models:
- **Callback model**: Background thread calls user callback when I/O completes
- **Polling model**: User calls `naso_check_read_completion` to check completion

These were not properly integrated. The polling model expected the background thread to do actual I/O into user buffers, but it only set completion flags.

### Changes Made

#### 1. FFI Layer (`crates/naso-ffi/src/lib.rs`)
- **Added `bytes_read` and `bytes_written` fields** to `AsyncRegistration` struct
- **Modified `naso_read_async` / `naso_write_async`** to store user buffer pointer/length
- **Added `register_stream_with_buffer`** function to register with buffer info
- **Updated background thread (`poll_once`)** to actually perform I/O into user buffers when READABLE/WRITABLE events fire
- **Fixed `naso_check_read_completion` / `naso_check_write_completion`** to return bytes transferred instead of just 0/1

#### 2. Async Benchmark (`examples/bench_async_full.naso`)
- Updated to use the new polling API correctly
- Increased read buffer from 16 to 1024 bytes
- Removed redundant sync read/write calls - data is already in user buffers from async operations

## Performance Analysis

### Naso Async: 2,350 req/s (35ms avg latency)
- **Strengths**: Works on gVisor (kernel 4.19), no io_uring required
- **Bottlenecks**: 
  - Single background thread polling every 100µs
  - Extra memcpy from kernel → user buffer → user buffer
  - mio/epoll overhead vs io_uring
  - gVisor syscall overhead

### Rust Tokio: 7,743 req/s (3ms avg latency)
- **Advantages**: Highly optimized async runtime, native epoll, zero-copy where possible
- **Native Linux kernel** (not gVisor)

## Phase 3 Achievements

✅ **mio/epoll backend fully implemented and working on gVisor**  
✅ **Async FFI functions: `naso_read_async`, `naso_write_async`, `naso_check_read_completion`, `naso_check_write_completion`**  
✅ **Background thread does actual I/O into user buffers**  
✅ **Async benchmark runs and achieves >2,300 req/s (target was >500)**  
✅ **Significant improvement over sync (727 → 2,350 req/s = 3.2× speedup)**  

## Files Modified

| File | Changes |
|------|---------|
| `crates/naso-ffi/src/lib.rs` | Core async completion fix (buffer storage, background I/O, check completion) |
| `examples/bench_async_full.naso` | Updated benchmark to use new API |
| `crates/naso-ffi/Cargo.toml` | Feature flags: `default-async-mio` (default), `io-uring` |

## How to Run Benchmarks

```bash
# Async Naso
cd /home/node/naso
/home/node/naso/deploy_package/bench_runner &
wrk -t4 -c100 -d10s http://127.0.0.1:8099/plaintext

# Rust Tokio
./target/release/bench_tokio_server &
wrk -t4 -c100 -d10s http://127.0.0.1:8093/plaintext
```