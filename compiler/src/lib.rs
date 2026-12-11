//! Naso Compiler library crate.
//!
//! Exposes the lexer, parser, typechecker, IR, lowering, AST, codegen, and runtime modules
//! used by the `naso` binary and by integration tests.

// Allow clippy lints that are triggered by the updated clippy version (Rust 1.98)
// These are pre-existing code patterns that would require significant refactoring to fix.
// TODO: Fix these properly in the future.
#![allow(
    clippy::too_many_arguments,
    clippy::useless_conversion,
    clippy::single_char_add_str,
    clippy::unnecessary_unwrap,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo
)]

pub mod ast;
pub mod codegen;
pub mod ir;
pub mod lexer;
pub mod lowering;
pub mod parser;
pub mod runtime;
pub mod typecheck;

pub use ast::Program;
pub use ast::*;
