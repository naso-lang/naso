# Naso Async/Await Guide

## Overview

Naso supports async/await with a pluggable backend architecture. The async runtime is designed to work across different platforms:

- **mio/epoll** (default) - Works everywhere including gVisor, macOS, Windows
- **io_uring** (Linux 5.1+) - High-performance backend using Linux's io_uring interface

## Quick Start

```naso
async fn fetch_data() -> String {
    let response = await http_get("https://api.example.com/data");
    response.body
}

fn main() {
    let handle = async { fetch_data() };
    let result = await handle;
    print(result);
}
```

## Feature Flags

| Feature | Description | Platforms |
|---------|-------------|-----------|
| `default` | mio/epoll backend | Linux, macOS, Windows, gVisor |
| `io-uring` | Linux io_uring backend | Linux 5.1+ only |

### Building

```bash
# Default (mio/epoll - works everywhere)
cargo build --release

# With io_uring (Linux 5.1+ only)
cargo build --release --features io-uring
```

## Platform Support

| Platform | Default Backend | io_uring Backend |
|----------|-----------------|------------------|
| Linux 5.1+ | ✅ mio/epoll | ✅ io_uring |
| Linux < 5.1 | ✅ mio/epoll | ❌ Not available |
| gVisor | ✅ mio/epoll | ❌ Not available (kernel 4.19) |
| macOS | ✅ kqueue | ❌ Not available |
| Windows | ✅ IOCP | ❌ Not available |

## Auto-Detection

The `ensure_default_async_backend()` function automatically selects the best available backend:

```rust
pub fn ensure_default_async_backend() {
    #[cfg(feature = "io-uring")]
    {
        if io_uring_available() {
            ensure_uring_background_thread();
            return;
        }
    }
    ensure_mio_background_thread();
}
```

### Detection Logic

1. **Kernel version check**: Reads `/proc/sys/kernel/osrelease`, requires Linux 5.1+
2. **Syscall check**: Attempts to create `IoUring::new(8)` to verify syscall support

## FFI Functions

### Async Operations (mio/epoll)

```rust
// Async read with polling
pub extern "C" fn naso_read_async(fd: u64, buf: *mut u8, len: u64, cb: *mut u8, cb_len: u64) -> u64;
pub extern "C" fn naso_check_read_completion(fd: u64) -> u64;

// Async write with polling
pub extern "C" fn naso_write_async(fd: u64, buf: *const u8, len: u64, cb: *mut u8, cb_len: u64) -> u64;
pub extern "C" fn naso_check_write_completion(fd: u64) -> u64;

// Async accept with polling
pub extern "C" fn naso_tcp_accept_async(listener_fd: u64, out: *mut u64, out_len: u64, cb: *mut u8, cb_len: u64) -> u64;
pub extern "C" fn naso_check_accept_completion(fd: u64) -> u64;

// Yield control
pub extern "C" fn naso_yield() -> u64;
```

### Async Operations (io_uring)

```rust
// High-performance batched operations
pub extern "C" fn naso_read_uring(fd: u64, buf: *mut u8, len: u64, cb: *mut u8) -> u64;
pub extern "C" fn naso_write_uring(fd: u64, buf: *const u8, len: u64, cb: *mut u8) -> u64;
pub extern "C" fn naso_tcp_accept_uring(listener_fd: u64, out: *mut u64, cb: *mut u8) -> u64;
```

## Usage Example: HTTP Server

```naso
extern "C" {
    fn naso_mio_init() -> u64;
    fn naso_tcp_bind(addr: *u8, len: u64) -> u64;
    fn naso_poll_add_listener(fd: u64, out: *mut u64, cb: *u8, cb_len: u64) -> u64;
    fn naso_check_accept_completion(fd: u64) -> u64;
    fn naso_accept_get_client(out: *u64) -> u64;
    fn naso_poll_add_stream(fd: u64, interest: u32) -> u64;
    fn naso_read_async(fd: u64, buf: *u8, len: u64, cb: *u8, cb_len: u64) -> u64;
    fn naso_check_read_completion(fd: u64) -> u64;
    fn naso_write(fd: u64, buf: *u8, len: u64) -> u64;
    fn naso_close(fd: u64) -> u64;
    fn naso_yield() -> u64;
}

fn handle_client(fd: u64) {
    naso_poll_add_stream(fd, 1);  // READABLE
    
    let mut buf = [0u8; 1024];
    naso_read_async(fd, buf.as_mut_ptr(), buf.len() as u64, 0 as *u8, 0);
    
    // Wait for completion
    while naso_check_read_completion(fd) == 0 {
        naso_yield();
    }
    
    // Read actual data
    let _ = naso_read(fd, buf.as_mut_ptr(), 1024);
    
    // Send response
    let response = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\nHello, World!";
    naso_write(fd, response.as_ptr(), response.len());
    naso_close(fd);
}

fn main() {
    naso_mio_init();
    
    let addr = b"0.0.0.0:8099\0";
    let fd = naso_tcp_bind(addr.as_ptr(), addr.len() - 1);
    
    let mut out = [0u64, 0];
    naso_poll_add_listener(fd, out.as_mut_ptr(), 0 as *u8, 0);
    
    loop {
        // Poll for new connections
        while naso_check_accept_completion(fd) == 0 {
            naso_yield();
        }
        
        let client_fd = naso_accept_get_client(out.as_mut_ptr());
        handle_client(client_fd);
    }
}
```

## Compiler Integration

### Async Function Detection

The compiler automatically detects `async fn` and marks them for state machine lowering:

```rust
// In type checker
pub fn mark_async_in_mir(checker: &mut TypeChecker, func: &Function) -> Result<(), TypeError> {
    if func.is_async {
        // Verify async function is well-formed
        check_async_body(checker, &func.body)?;
        checker.env.mark_function_async(&func.name);
    }
    Ok(())
}
```

### State Machine Lowering

Async functions are lowered to state machines:

```rust
// Compiler lowering
pub fn lower_async_function(
    module: &mut PirModule,
    func: &PirFunction,
    is_async: bool,
) -> CodegenResult<AsyncFunctionInfo> {
    if !is_async { return Ok(non_async_info); }
    
    // Collect await points
    let await_points = collect_await_points(&func.body);
    
    // Generate state machine struct
    generate_state_machine_struct(module, &info)?;
    
    // Generate poll function
    generate_poll_function(module, &info)?;
    
    Ok(info)
}
```

### FFI Code Generation

```rust
// In codegen/ffi.rs
pub fn gen_naso_read_async<'ctx>(...) -> CodegenResult<IntValue<'ctx>> { ... }
pub fn gen_poll_read_completion<'ctx>(...) -> CodegenResult<()> { ... }
```

## Migration Guide

### From Sync to Async

```naso
// Before (sync)
fn read_all(fd: u64) -> String {
    let mut buf = [0u8; 4096];
    let n = naso_read(fd, buf.as_mut_ptr(), buf.len());
    String::from_utf8_lossy(&buf[..n]).to_string()
}

// After (async)
async fn read_all_async(fd: u64) -> String {
    let mut buf = [0u8; 4096];
    naso_read_async(fd, buf.as_mut_ptr(), buf.len() as u64, 0 as *u8, 0);
    
    while naso_check_read_completion(fd) == 0 {
        naso_yield();
    }
    
    let n = naso_read(fd, buf.as_mut_ptr(), buf.len());
    String::from_utf8_lossy(&buf[..n]).to_string()
}
```

## Performance Characteristics

| Backend | Syscalls/req | Latency | Throughput |
|---------|-------------|---------|------------|
| mio/epoll | 4-6 | Medium | ~200-400 req/s (gVisor) |
| io_uring | 1-2 (batched) | Low | ~1000+ req/s (native Linux) |

## Troubleshooting

### "io_uring not available"
- Check kernel: `uname -r` (need 5.1+)
- Check feature: `cargo build --features io-uring`
- Verify: `ls /dev/io_uring`

### "Async not working on gVisor"
- gVisor uses kernel 4.19, io_uring requires 5.1+
- Use default mio/epoll backend (works everywhere)
- Sync accept + async read pattern recommended

### "Compilation failed with io_uring"
- Ensure `liburing-dev` installed: `apt-get install liburing-dev`
- Check Rust version: `rustc --version` (need 1.70+)

## See Also

- [CI/CD Documentation](CI.md) - Testing on multiple platforms
- [FFI Reference](../compiler/src/codegen/ffi.rs) - Complete FFI function list
- [Compiler Lowering](../compiler/src/codegen/async_lowering.rs) - State machine implementation