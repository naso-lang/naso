// @generated
#[cfg(feature = "cranelift")]
/// Cranelift Backend
///
/// Provides fast JIT compilation via Cranelift for development/debugging.
pub mod jit;
#[cfg(feature = "cranelift")]
pub mod pgo_hybrid;
#[cfg(feature = "cranelift")]
pub mod self_optimizing_jit;

#[cfg(feature = "cranelift")]
pub use jit::{CraneliftJit, compile_and_execute};
#[cfg(feature = "cranelift")]
pub use pgo_hybrid::{
    AotRecompiler, AotRecompilerConfig, HybridPgoConfig, HybridPgoManager, HybridPipeline,
    LlvmPgoData, LlvmPgoFunctionEntry, LlvmPgoHint, PgoDatabase, PipelineState, SerializableHint,
    SerializableProfile,
};
#[cfg(feature = "cranelift")]
pub use self_optimizing_jit::{
    CompilationTier, JitConfig, JitStats, OptLevel, OsrEntryPoint, OsrManager, PgoDataCollector,
    SelfOptimizingJit, StateMapping, TierThresholds,
};
