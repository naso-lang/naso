---
title: "Naso Documentation"
weight: 1
---

# Naso Language Documentation

This documentation covers the Naso programming language, a systems language integrating **Quantitative Type Theory (QTT)**, **Mutable Value Semantics (MVS)**, **automatic uncomputation**, and **polyhedral cross-hardware compilation** with an embedded **Z3 SMT prover**.

## Documentation Structure

| Section | Description |
|---------|-------------|
| [Language Specification](/docs/spec/) | Complete formal grammar, type rules, and operational semantics |
| [Quantitative Type Theory](/docs/qtt/) | Deep dive into QTT quantities, semiring, and typing judgments |
| [Standard Library](/docs/stdlib/) | API reference for `std::quantum`, `std::tensor`, `std::sys`, `std::alloc` |
| [Formal Verification](/docs/verification/) | `naso-verify` SMT engine, error codes, and soundness proofs |
| [Limitations (Measured)](/docs/LIMITATIONS/) | Capability matrix generated from tests — what each backend actually accepts/refuses |

## Quick Start

```bash
# Install Naso toolchain (from source, requires LLVM 17)
git clone https://github.com/naso-lang/naso
cd naso
cargo install --path compiler --features llvm

# Verify installation
naso --help
```

**Note**: There is no `naso new` or `naso run` command yet. Use `naso build` to compile and `naso check` to type-check.

## Hello World: Bell Pair

```naso
fn main() -> [0] Proof {
    let q0 = qalloc();
    let q1 = qalloc();
    hadamard(inout q0);
    cnot(inout q0, inout q1);
    // q0, q1 now form a Bell pair |00⟩ + |11⟩
    // Automatic uncomputation on scope exit
}
```

## Core Concepts at a Glance

| Concept | Notation | Runtime Behavior |
|---------|----------|------------------|
| **Erased/Proof** | `[0] T` | Fully eliminated during codegen |
| **Linear/Unique** | `[1] T` | Must be consumed exactly once |
| **Classical/Unbounded** | `[*] T` | Unlimited copies, implicit drops |
| **Bounded** | `[N] T` | Static quantity bounded by polyhedral domain |
| **Mutable Reference** | `inout x: [1] T` | Exclusive write access, copy-in/copy-out |

## What Works Today (Measured)

- **LLVM backend**: Native execution of quantum + classical kernels
- **Sub-byte i4 tensors**: Real packing — 2 values/byte, measured by execution test
- **naso-verify**: 68 tests passing, exit codes 0/1/2 for discharged/refuted/undecided
- **naso-gates**: CPU state-vector simulator for QIR intrinsics
- **naso_std tensor ops**: Element-wise ops compute real values
- **QIR emission**: Structural (validated circuit text)
- **WGSL emission**: Validated with `naga`
- **Playground**: WASM compiler at https://play.nasolang.org/

## Known Gaps (Honest)

- **Cranelift backend**: Not implemented (explicitly refused)
- **`naso-ffi` / `naso-async-runtime`**: Compilation errors
- **`naso verify` subcommand**: Doesn't exist — use `naso-verify` binary
- **`u4` distinct from `i4`**: Not implemented
- **Float reasoning**: Exact reals only, NOT IEEE-754
- **`round`**: Axiomatized by bounding property
- **Odd `i4` extents**: Partial trailing byte — unspecified

## Next Steps

- Start with the [Language Specification](/docs/spec/) for formal grammar and semantics
- Learn [Quantitative Type Theory](/docs/qtt/) for resource-aware programming
- Explore the [Standard Library](/docs/stdlib/) for quantum and polyhedral APIs
- Understand [Formal Verification](/docs/verification/) for provably correct code
- Read [Limitations](/docs/LIMITATIONS/) for measured capability matrix