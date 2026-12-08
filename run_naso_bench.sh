#!/bin/bash
# Build and run Naso benchmark server

set -e

echo "=== Building Naso benchmark server ==="

# Compile Naso to LLVM IR
/home/node/naso/target/release/naso build --target llvm examples/bench_simple.naso -o /tmp/bench_simple.ll

# Compile LLVM IR to object file
llc -opaque-pointers -filetype=obj /tmp/bench_simple.ll -o /tmp/bench_simple.o

# Create static library
ar rcs /tmp/libbench_simple.a /tmp/bench_simple.o

# Create Rust wrapper
cat > /tmp/naso_bench_wrapper.rs << 'EOF'
// Rust wrapper to call Naso main function
extern "C" {
    fn naso_main() -> u64;
}

fn main() {
    println!("Starting Naso benchmark server...");
    unsafe {
        naso_main();
    }
}
EOF

# Compile wrapper and link with Naso libraries
rustc --edition 2018 \
    -L /home/node/naso/target/release \
    -L /tmp \
    -l static=bench_simple \
    -l static=naso_ffi \
    -l unwind \
    -l pthread \
    -l dl \
    -l m \
    -l rt \
    -l gcc_s \
    -l c \
    -l util \
    /tmp/naso_bench_wrapper.rs -o /tmp/naso_bench_server

echo "=== Starting Naso benchmark server ==="
/tmp/naso_bench_server &
SERVER_PID=$!

# Wait for server to start
sleep 3

# Run benchmark
echo "=== Running benchmark ==="
for i in {1..100}; do
    curl -s http://127.0.0.1:8099/plaintext > /dev/null 2>&1
done

# Kill server
kill $SERVER_PID 2>/dev/null
wait $SERVER_PID 2>/dev/null

echo "=== Done ==="