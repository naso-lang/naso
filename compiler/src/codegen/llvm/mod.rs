//! LLVM Backend
//!
//! Provides LLVM IR generation via inkwell bindings.

#[cfg(feature = "llvm")]
pub mod abi_guard;
#[cfg(feature = "llvm")]
pub mod access_emission;
#[cfg(feature = "llvm")]
pub mod async_lowering;
#[cfg(feature = "llvm")]
pub mod devirtualization;
#[cfg(feature = "llvm")]
pub mod expr_lowering;
#[cfg(feature = "llvm")]
pub mod function_emission;
#[cfg(feature = "llvm")]
pub mod loop_emission;
#[cfg(feature = "llvm")]
pub mod module_builder;
#[cfg(feature = "llvm")]
pub mod parallel;
#[cfg(feature = "llvm")]
pub mod polyhedral_auto_scheduler;
#[cfg(feature = "llvm")]
pub mod polyhedral_opts;
#[cfg(feature = "llvm")]
pub mod quantum_classical_coopt;
#[cfg(feature = "llvm")]
pub mod runtime_check_emitter;
#[cfg(feature = "llvm")]
pub mod schedule_lowering;
#[cfg(feature = "llvm")]
pub mod type_lowering;
#[cfg(feature = "llvm")]
pub mod value_builder;

#[cfg(feature = "llvm")]
pub use access_emission::AccessEmitter;
#[cfg(feature = "llvm")]
pub use async_lowering::{AsyncLowerer, AsyncLoweringExt};
#[cfg(feature = "llvm")]
pub use devirtualization::{
    ConcreteVTable, DevirtualizationCandidate, DevirtualizationPass, DevirtualizationResult,
    DevirtualizationStats, TraitObjectLayout, VTableEntry,
};
#[cfg(feature = "llvm")]
pub use expr_lowering::PirExprLowerer;
#[cfg(feature = "llvm")]
pub use function_emission::{
    ENTRY_SYMBOL, emission_order, entry_function_index, primary_symbol, symbol_for, symbols_for,
};
#[cfg(feature = "llvm")]
pub use loop_emission::LoopEmitter;
#[cfg(feature = "llvm")]
pub use module_builder::LLVMModuleBuilder;
#[cfg(feature = "llvm")]
pub use parallel::ParallelEmitter;
#[cfg(feature = "llvm")]
pub use polyhedral_auto_scheduler::{
    AutoSchedulerConfig, PolyhedralAutoScheduler, ScheduleTreeOptimizer, TargetArch,
};
#[cfg(feature = "llvm")]
pub use polyhedral_opts::PolyhedralOptimizer;
#[cfg(feature = "llvm")]
pub use quantum_classical_coopt::{
    ClassicalParam, ClassicalRegisterInfo, ClassicalValue, CoOptimizationConfig,
    HybridKernelBuilder, QCBoundary, QCBoundaryInfo, QuantumClassicalCoOptimizer,
    QuantumHardwareTarget, QuantumOp, QuantumRegisterInfo, UnifiedScheduleNode,
    UnifiedScheduleTree,
};
#[cfg(feature = "llvm")]
pub use runtime_check_emitter::{RuntimeCheckEmitter, emit_inline_check};
#[cfg(feature = "llvm")]
pub use schedule_lowering::{ScheduleLowering, lower_schedule_tree};
#[cfg(feature = "llvm")]
pub use type_lowering::{LlvmType, LlvmTypeLowering};
#[cfg(feature = "llvm")]
pub use value_builder::LlvmValueBuilder;
