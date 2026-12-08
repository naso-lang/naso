# Naso CI/CD Documentation

## Overview

This document describes the continuous integration and deployment setup for the Naso project, including testing across multiple platforms and the async/await feature testing.

## Workflows

### 1. Main Test Workflow (`.github/workflows/test.yml`)

Runs on every push and PR to main/develop branches.

**Matrix Testing:**
- **OS**: Ubuntu 22.04, Ubuntu 24.04, macOS-latest, Windows-latest
- **Features**: default, io-uring
- **Exclusions**: io-uring only tested on Linux

**Steps:**
1. Checkout code
2. Install Rust stable with rustfmt/clippy
3. Cache cargo dependencies
4. Install system dependencies (liburing, llvm, etc.)
5. Format check (`cargo fmt --check`)
6. Lint (`cargo clippy -D warnings`)
7. Build (`cargo build --workspace --features "${{ matrix.features }}"`)
7. Test (`cargo test --workspace --features "${{ matrix.features }}"`)
8. Async-specific tests

### 2. gVisor Async Test (`.github/workflows/gvisor-test.yml`)

Runs on Agent37's gVisor environment to validate async on sandboxed Linux.

**Schedule:** Daily at 2 AM UTC + on push/PR to relevant files

**Tests:**
1. Verify gVisor environment (kernel 4.19)
2. Build with mio/epoll backend (default)
3. Run sync test suite
4. Test async compilation and lowering
4. Test async runtime on gVisor (mio/epoll backend)
5. Verify mio backend is used (not io_uring)
6. Test async feature detection (`mark_async_in_mir`)
6. Run bench_simple (sync baseline) with wrk

**Expected Results:**
- Kernel: 4.19.0-gvisor
- io_uring: Not available (kernel < 5.1)
- Backend: mio/epoll
- Sync benchmark: ~200-400 req/s

### 3. Native Linux io_uring Test (Self-hosted)

Requires self-hosted runner with native Linux 5.1+ kernel.

**Tests:**
1. Verify io_uring support (`/dev/io_uring` exists)
2. Build with `--features io-uring`
3. Test io_uring backend
4. Benchmark with wrk

**Expected Results:**
- Kernel: 5.1+ (e.g., 5.15, 6.1)
- io_uring: Available
- Backend: io_uring
- Benchmark: >500 req/s target

## Running Locally

### All Tests (Default Backend)
```bash
cargo test --workspace
```

### With io_uring Feature
```bash
cargo test --workspace --features io-uring
```

### Format Check
```bash
cargo fmt --all -- --check
```

### Lint
```bash
cargo clippy --all-targets --all-features -- -D warnings
```

## Agent37 Integration

### Exposing Local Services
```bash
# Start your server
nohup /tmp/cargo-target/release/bench_runner >/tmp/server.log 2>&1 &

# Expose on Agent37
agent37 expose 8099 --label "Naso Benchmark"
# Returns: {"url": "https://xxx.agent37.app/plaintext"}

# To survive restarts, add to ~/.agent37/hooks/post-restart.sh:
echo 'nohup /tmp/cargo-target/release/bench_runner >/tmp/server.log 2>&1 &' >> ~/.agent37/hooks/post-restart.sh
```

### Scheduling Recurring Tests
```bash
# Add daily gVisor test at 2 AM UTC
agent37 cron add \
  --schedule "0 2 * * *" \
  --prompt "Run gVisor async test: cargo test --package naso-compiler --lib async" \
  --timezone UTC
```

## Environment Variables

| Variable | Description |
|----------|-------------|
| `RUST_BACKTRACE=1` | Enable backtraces on panic |
| `RUST_LOG=debug` | Enable debug logging |
| `CARGO_INCREMENTAL=0` | Disable incremental compilation (CI) |

## Troubleshooting CI

### "liburing not found"
```bash
# Ubuntu/Debian
sudo apt-get install liburing-dev

# Fedora/RHEL
sudo dnf install liburing-devel
```

### "LLVM not found"
```bash
# Ubuntu
sudo apt-get install llvm-17-dev clang-17 lld-17

# macOS
brew install llvm
```

### "Test timeout on gVisor"
- gVisor has slower syscall emulation
- Increase timeout: `timeout-minutes: 30`
- Reduce test scope for gVisor

### "io_uring build fails"
```bash
# Check kernel
uname -r  # Need 5.1+

# Check device
ls -la /dev/io_uring

# Install liburing
sudo apt-get install liburing-dev
```

## Badges

Add to README.md:
```markdown
![CI](https://github.com/naso-lang/naso/workflows/Test/badge.svg)
![gVisor Test](https://github.com/naso-lang/naso/workflows/gVisor%20Async%20Test/badge.svg)
```