use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    // Tell cargo to re-run if the naso source changes
    println!("cargo:rerun-if-changed=../examples/bench_async_full.naso");
    eprintln!("BUILD_SCRIPT: Starting bench_async_full compilation");

    // Get the target directory
    let out_dir = env::var("OUT_DIR").unwrap();
    let target_dir = PathBuf::from(&out_dir).ancestors().nth(3).unwrap().to_path_buf();

    // Path to the naso compiler
    let naso_compiler = PathBuf::from("/tmp/cargo-target/release/naso");

    // Path to the naso-ffi static library
    let naso_ffi_lib = PathBuf::from("/tmp/cargo-target/release/libnaso_ffi.a");

    // Extract naso_ffi object file from the static library
    let naso_ffi_obj = PathBuf::from(&out_dir).join("naso_ffi.o");
    let mut cmd = Command::new("ar");
    cmd.args(["x", naso_ffi_lib.to_str().unwrap()])
       .current_dir(&out_dir);
    let status = cmd.status().expect("Failed to extract naso_ffi.a");
    assert!(status.success(), "ar extract failed");
    // Find the naso_ffi object file (not compiler_builtins)
    let entries = std::fs::read_dir(&out_dir).unwrap();
    for entry in entries {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("naso_ffi-") && name.ends_with(".o") {
            std::fs::rename(entry.path(), &naso_ffi_obj).unwrap();
            break;
        }
    }
    assert!(naso_ffi_obj.exists(), "naso_ffi object file not found");

    // Compile bench_async_full.naso to LLVM IR
    let ll_path = PathBuf::from(&out_dir).join("bench_async_full.ll");
    let obj_path = PathBuf::from(&out_dir).join("bench_async_full.o");

    eprintln!("BUILD_SCRIPT: Compiling with naso compiler to {}", ll_path.display());

    // Run naso compiler to generate LLVM IR
    let mut cmd = Command::new(&naso_compiler);
    cmd.args(["build", "--target", "llvm", "../examples/bench_async_full.naso", "-o"])
       .arg(&ll_path);
    let status = cmd.status().expect("Failed to run naso compiler");
    assert!(status.success(), "Naso compilation failed");

    eprintln!("BUILD_SCRIPT: Compiling LLVM IR to object file");

    // Compile LLVM IR to object file using llc
    let llc_path = "/tmp/clang+llvm-14.0.6-x86_64-linux-gnu-rhel-8.4/bin/llc";
    let mut cmd = Command::new(llc_path);
    cmd.args(["-filetype=obj", ll_path.to_str().unwrap(), "-o", obj_path.to_str().unwrap()]);
    let status = cmd.status().expect("Failed to run llc");
    assert!(status.success(), "llc compilation failed");

    eprintln!("BUILD_SCRIPT: Creating static library");

    // Link the object files into a static library (including naso_ffi)
    let static_lib = PathBuf::from(&out_dir).join("libbench_async_full.a");
    let mut cmd = Command::new("ar");
    cmd.args(["rcs", static_lib.to_str().unwrap(), obj_path.to_str().unwrap(), naso_ffi_obj.to_str().unwrap()]);
    let status = cmd.status().expect("Failed to run ar");
    assert!(status.success(), "ar failed");

    eprintln!("BUILD_SCRIPT: Build complete");

    // Tell cargo to link the static library
    println!("cargo:rustc-link-search=native={}", out_dir);
    println!("cargo:rustc-link-search=native=/tmp/cargo-target/release");
    println!("cargo:rustc-link-search=native=/usr/lib/x86_64-linux-gnu");
    println!("cargo:rustc-link-lib=static=bench_async_full");
    // unwind is available as shared library only
    println!("cargo:rustc-link-lib=unwind");
    println!("cargo:rustc-link-lib=pthread");
    println!("cargo:rustc-link-lib=dl");
    println!("cargo:rustc-link-lib=m");
    println!("cargo:rustc-link-lib=rt");
    println!("cargo:rustc-link-lib=gcc_s");
    println!("cargo:rustc-link-lib=c");
    println!("cargo:rustc-link-lib=util");
    // Allow duplicate symbols from naso_ffi's std
    println!("cargo:rustc-link-arg=-Wl,--allow-multiple-definition");
}