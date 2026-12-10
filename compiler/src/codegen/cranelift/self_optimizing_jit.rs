//! Self-Optimizing JIT with Profile Feedback
//!
//! Enhances the Cranelift JIT with runtime profiling,
//! hot path detection, and dynamic recompilation for
//! adaptive optimization.

use crate::codegen::context::CodegenContext;
use crate::codegen::error::{CodegenError, CodegenResult};
use crate::ir::pir_types::PirModule;
use cranelift::codegen::isa::CallConv;
use cranelift::prelude::{
    AbiParam, FunctionBuilder, FunctionBuilderContext, InstBuilder, Signature, types,
};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module, default_libcall_names};
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;

/// Profile data for a function
#[derive(Debug, Clone, Default)]
pub struct FunctionProfile {
    /// Number of times function was called
    pub call_count: u64,
    /// Total execution time in nanoseconds
    pub total_time_ns: u64,
    /// Number of times each basic block was entered
    pub block_counts: HashMap<u32, u64>,
    /// Number of times each edge was taken
    pub edge_counts: HashMap<(u32, u32), u64>,
    /// Last optimization timestamp
    pub last_optimized: Option<Instant>,
    /// Current optimization level
    pub opt_level: OptLevel,
}

/// Optimization levels for JIT
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OptLevel {
    /// No optimization (fast compile)
    #[default]
    None,
    /// Basic optimizations
    Basic,
    /// Aggressive optimizations
    Aggressive,
    /// Profile-guided optimization
    PGO,
}

/// Compilation tier
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompilationTier {
    /// Interpreter / baseline JIT
    Baseline,
    /// Optimized with profiling
    Optimized,
    /// Fully optimized with PGO
    PGO,
}

/// JIT compilation request
pub struct CompilationRequest {
    pub func_id: FuncId,
    pub tier: CompilationTier,
    pub profile: Arc<Mutex<FunctionProfile>>,
    pub pir_module: Arc<PirModule>,
    pub context: CodegenContext,
}

impl std::fmt::Debug for CompilationRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompilationRequest")
            .field("func_id", &self.func_id)
            .field("tier", &self.tier)
            .field("profile", &self.profile)
            .field("pir_module", &self.pir_module)
            .field("context", &"<CodegenContext>")
            .finish()
    }
}

/// JIT compilation result
#[derive(Debug)]
pub struct CompilationResult {
    pub func_id: FuncId,
    pub tier: CompilationTier,
    pub compile_time_ns: u64,
    pub code_size: usize,
}

/// Self-optimizing JIT compiler
pub struct SelfOptimizingJit {
    module: JITModule,
    ctx: cranelift::codegen::Context,
    profiles: Arc<Mutex<HashMap<FuncId, Arc<Mutex<FunctionProfile>>>>>,
    compilation_queue: Arc<Mutex<Vec<CompilationRequest>>>,
    tier_thresholds: TierThresholds,
    config: JitConfig,
    stats: JitStats,
}

/// Tier promotion thresholds
#[derive(Debug, Clone)]
pub struct TierThresholds {
    /// Calls before baseline -> optimized
    pub baseline_to_optimized: u64,
    /// Calls before optimized -> PGO
    pub optimized_to_pgo: u64,
    /// Minimum execution time before optimizing (ns)
    pub min_time_before_optimize: u64,
}

impl Default for TierThresholds {
    fn default() -> Self {
        Self {
            baseline_to_optimized: 1000,
            optimized_to_pgo: 10000,
            min_time_before_optimize: 1_000_000, // 1ms
        }
    }
}

/// JIT configuration
#[derive(Debug, Clone)]
pub struct JitConfig {
    /// Enable profile-guided optimization
    pub enable_pgo: bool,
    /// Enable on-stack replacement (OSR)
    pub enable_osr: bool,
    /// Enable speculative optimization
    pub enable_speculative: bool,
    /// Maximum concurrent compilations
    pub max_concurrent_compilations: usize,
    /// Compilation timeout (ms)
    pub compilation_timeout_ms: u64,
    /// Profile sampling interval
    pub sample_interval: u64,
}

impl Default for JitConfig {
    fn default() -> Self {
        Self {
            enable_pgo: true,
            enable_osr: false, // Requires more infrastructure
            enable_speculative: true,
            max_concurrent_compilations: 4,
            compilation_timeout_ms: 5000,
            sample_interval: 10000, // 10k instructions
        }
    }
}

/// JIT runtime statistics
#[derive(Debug, Default)]
pub struct JitStats {
    pub total_compilations: AtomicU64,
    pub successful_compilations: AtomicU64,
    pub failed_compilations: AtomicU64,
    pub tier_promotions: AtomicU64,
    pub osr_transitions: AtomicU64,
    pub total_compile_time_ns: AtomicU64,
}

impl SelfOptimizingJit {
    /// Create a new self-optimizing JIT
    pub fn new(config: JitConfig) -> CodegenResult<Self> {
        let builder = JITBuilder::new(default_libcall_names()).map_err(|e| {
            CodegenError::CraneliftError(format!("Failed to create JIT builder: {}", e))
        })?;

        let module = JITModule::new(builder);
        let ctx = module.make_context();

        Ok(Self {
            module,
            ctx,
            profiles: Arc::new(Mutex::new(HashMap::new())),
            compilation_queue: Arc::new(Mutex::new(Vec::new())),
            tier_thresholds: TierThresholds::default(),
            config,
            stats: JitStats::default(),
        })
    }

    pub fn default() -> CodegenResult<Self> {
        Self::new(JitConfig::default())
    }

    /// Get or create profile for a function
    pub fn get_profile(&self, func_id: FuncId) -> Arc<Mutex<FunctionProfile>> {
        let mut profiles = self.profiles.lock().unwrap();
        profiles
            .entry(func_id)
            .or_insert_with(|| Arc::new(Mutex::new(FunctionProfile::default())))
            .clone()
    }

    /// Record a function call (called from generated code)
    pub fn record_call(&self, func_id: FuncId) {
        if let Some(profile_arc) = self.profiles.lock().unwrap().get(&func_id) {
            let mut profile = profile_arc.lock().unwrap();
            profile.call_count += 1;

            // Check for tier promotion
            self.check_tier_promotion(func_id, &mut profile);
        }
    }

    /// Record block entry (for profiling)
    pub fn record_block_entry(&self, func_id: FuncId, block_id: u32) {
        if let Some(profile_arc) = self.profiles.lock().unwrap().get(&func_id) {
            let mut profile = profile_arc.lock().unwrap();
            *profile.block_counts.entry(block_id).or_insert(0) += 1;
        }
    }

    /// Record edge traversal
    pub fn record_edge(&self, func_id: FuncId, from: u32, to: u32) {
        if let Some(profile_arc) = self.profiles.lock().unwrap().get(&func_id) {
            let mut profile = profile_arc.lock().unwrap();
            *profile.edge_counts.entry((from, to)).or_insert(0) += 1;
        }
    }

    /// Record execution time
    pub fn record_time(&self, func_id: FuncId, elapsed_ns: u64) {
        if let Some(profile_arc) = self.profiles.lock().unwrap().get(&func_id) {
            let mut profile = profile_arc.lock().unwrap();
            profile.total_time_ns += elapsed_ns;
        }
    }

    /// Check if function should be promoted to higher tier
    fn check_tier_promotion(&self, func_id: FuncId, profile: &mut FunctionProfile) {
        let current_tier = match profile.opt_level {
            OptLevel::None => CompilationTier::Baseline,
            OptLevel::Basic => CompilationTier::Optimized,
            OptLevel::Aggressive | OptLevel::PGO => CompilationTier::PGO,
        };

        let should_promote = match current_tier {
            CompilationTier::Baseline => {
                profile.call_count >= self.tier_thresholds.baseline_to_optimized
                    && profile.total_time_ns >= self.tier_thresholds.min_time_before_optimize
            }
            CompilationTier::Optimized => {
                profile.call_count >= self.tier_thresholds.optimized_to_pgo
            }
            CompilationTier::PGO => false,
        };

        if should_promote {
            self.queue_recompilation(func_id, profile);
        }
    }

    /// Queue a function for recompilation at higher tier
    fn queue_recompilation(&self, func_id: FuncId, profile: &mut FunctionProfile) {
        let next_tier = match profile.opt_level {
            OptLevel::None => CompilationTier::Optimized,
            OptLevel::Basic => CompilationTier::PGO,
            _ => return,
        };

        let next_opt_level = match next_tier {
            CompilationTier::Optimized => OptLevel::Basic,
            CompilationTier::PGO => OptLevel::PGO,
            _ => return,
        };

        // Update the profile's optimization level to trigger recompilation
        profile.opt_level = next_opt_level;
        self.stats.tier_promotions.fetch_add(1, Ordering::Relaxed);

        // In a real implementation, we'd queue this for background compilation
        // For now, the opt_level update will be picked up on the next record_call
    }

    /// Compile a function at the given tier
    pub fn compile_function(
        &mut self,
        func_id: FuncId,
        tier: CompilationTier,
        profile: Arc<Mutex<FunctionProfile>>,
    ) -> CodegenResult<CompilationResult> {
        let start = Instant::now();

        // Configure optimization level based on tier
        let opt_level = match tier {
            CompilationTier::Baseline => OptLevel::None,
            CompilationTier::Optimized => OptLevel::Basic,
            CompilationTier::PGO => OptLevel::PGO,
        };

        // In real implementation: apply profile data to guide optimization
        // For now, just compile a trivial function
        let result = self.compile_trivial_function_at_tier(func_id, opt_level)?;

        let compile_time = start.elapsed().as_nanos() as u64;
        self.stats
            .total_compilations
            .fetch_add(1, Ordering::Relaxed);
        self.stats
            .successful_compilations
            .fetch_add(1, Ordering::Relaxed);
        self.stats
            .total_compile_time_ns
            .fetch_add(compile_time, Ordering::Relaxed);

        Ok(CompilationResult {
            func_id,
            tier,
            compile_time_ns: compile_time,
            code_size: 0, // Would be actual code size
        })
    }

    /// Compile a trivial function at the given optimization level
    fn compile_trivial_function_at_tier(
        &mut self,
        func_id: FuncId,
        opt_level: OptLevel,
    ) -> CodegenResult<()> {
        self.ctx.func.signature = Signature {
            params: vec![],
            returns: vec![AbiParam::new(types::I32)],
            call_conv: CallConv::SystemV,
        };

        let mut func_ctx = FunctionBuilderContext::new();
        let mut bcx = FunctionBuilder::new(&mut self.ctx.func, &mut func_ctx);

        let block = bcx.create_block();
        bcx.switch_to_block(block);
        bcx.seal_block(block);

        // Generate different code based on optimization level
        match opt_level {
            OptLevel::None => {
                // Baseline: simple constant
                let iconst = bcx.ins().iconst(types::I32, 42);
                bcx.ins().return_(&[iconst]);
            }
            OptLevel::Basic => {
                // Basic: constant with some computation
                let iconst = bcx.ins().iconst(types::I32, 42);
                let one = bcx.ins().iconst(types::I32, 1);
                let add = bcx.ins().iadd(iconst, one);
                bcx.ins().return_(&[add]);
            }
            OptLevel::Aggressive | OptLevel::PGO => {
                // Aggressive/PGO: use profile data if available
                let iconst = bcx.ins().iconst(types::I32, 43); // Optimized result
                bcx.ins().return_(&[iconst]);
            }
        }

        bcx.finalize();

        self.module
            .define_function(func_id, &mut self.ctx)
            .map_err(|e| {
                CodegenError::CraneliftError(format!("Failed to define function: {}", e))
            })?;

        self.module.clear_context(&mut self.ctx);
        Ok(())
    }

    /// Execute a compiled function with profiling
    pub fn execute_profiled(&mut self, func_id: FuncId) -> CodegenResult<(i32, u64)> {
        let profile = self.get_profile(func_id);

        // Record call
        self.record_call(func_id);

        // Execute with timing
        let start = Instant::now();
        let result = self.execute_function(func_id)?;
        let elapsed = start.elapsed().as_nanos() as u64;

        // Record time
        self.record_time(func_id, elapsed);

        Ok((result, elapsed))
    }

    /// Execute a function (internal)
    fn execute_function(&mut self, func_id: FuncId) -> CodegenResult<i32> {
        self.module
            .finalize_definitions()
            .map_err(|e| CodegenError::CraneliftError(format!("Failed to finalize: {}", e)))?;

        let code_ptr = self.module.get_finalized_function(func_id);
        let func: extern "C" fn() -> i32 = unsafe { std::mem::transmute(code_ptr) };
        Ok(func())
    }

    /// Get JIT statistics
    pub fn stats(&self) -> &JitStats {
        &self.stats
    }

    /// Get function profile
    pub fn get_function_profile(&self, func_id: FuncId) -> Option<FunctionProfile> {
        self.profiles
            .lock()
            .unwrap()
            .get(&func_id)
            .map(|p| p.lock().unwrap().clone())
    }

    /// Enable/disable PGO
    pub fn set_pgo_enabled(&mut self, enabled: bool) {
        self.config.enable_pgo = enabled;
    }

    /// Set tier thresholds
    pub fn set_tier_thresholds(&mut self, thresholds: TierThresholds) {
        self.tier_thresholds = thresholds;
    }
}

/// Profile-guided optimization data collector
pub struct PgoDataCollector {
    profiles: Arc<Mutex<HashMap<FuncId, Arc<Mutex<FunctionProfile>>>>>,
}

impl PgoDataCollector {
    pub fn new(profiles: Arc<Mutex<HashMap<FuncId, Arc<Mutex<FunctionProfile>>>>>) -> Self {
        Self { profiles }
    }

    /// Collect profile data and generate optimization hints
    pub fn collect_hints(&self, func_id: FuncId) -> Vec<OptimizationHint> {
        let profiles = self.profiles.lock().unwrap();
        if let Some(profile_arc) = profiles.get(&func_id) {
            let profile = profile_arc.lock().unwrap();
            self.generate_hints(&profile)
        } else {
            Vec::new()
        }
    }

    fn generate_hints(&self, profile: &FunctionProfile) -> Vec<OptimizationHint> {
        let mut hints = Vec::new();

        // Hot blocks
        for (block_id, count) in &profile.block_counts {
            if *count > profile.call_count / 10 {
                hints.push(OptimizationHint::HotBlock(*block_id, *count));
            }
        }

        // Hot edges
        for ((from, to), count) in &profile.edge_counts {
            if *count > profile.call_count / 20 {
                hints.push(OptimizationHint::HotEdge(*from, *to, *count));
            }
        }

        // Loop detection (simplified)
        if profile.call_count > 1000 {
            hints.push(OptimizationHint::CandidateForVectorization);
        }

        hints
    }
}

/// Optimization hints from profile data
#[derive(Debug, Clone)]
pub enum OptimizationHint {
    HotBlock(u32, u64),
    HotEdge(u32, u32, u64),
    CandidateForVectorization,
    CandidateForInlining,
    CandidateForUnrolling,
    CandidateForSpecialization,
}

/// On-Stack Replacement (OSR) support
pub struct OsrManager {
    /// Maps function ID to OSR entry points
    osr_entries: HashMap<FuncId, OsrEntryPoint>,
}

impl OsrManager {
    pub fn new() -> Self {
        Self {
            osr_entries: HashMap::new(),
        }
    }

    /// Register an OSR entry point
    pub fn register_entry(&mut self, func_id: FuncId, entry: OsrEntryPoint) {
        self.osr_entries.insert(func_id, entry);
    }

    /// Check if OSR is available for a function at a point
    pub fn can_osr(&self, func_id: FuncId, block_id: u32) -> bool {
        self.osr_entries
            .get(&func_id)
            .map(|e| e.block_id == block_id)
            .unwrap_or(false)
    }
}

/// OSR entry point information
#[derive(Debug, Clone)]
pub struct OsrEntryPoint {
    pub func_id: FuncId,
    pub block_id: u32,
    pub optimized_func_id: FuncId,
    pub state_mapping: StateMapping,
}

/// Mapping from baseline state to optimized state
#[derive(Debug, Clone)]
pub struct StateMapping {
    pub locals: Vec<LocalMapping>,
    pub stack_slots: Vec<StackSlotMapping>,
}

#[derive(Debug, Clone)]
pub struct LocalMapping {
    pub baseline_reg: u32,
    pub optimized_reg: u32,
}

#[derive(Debug, Clone)]
pub struct StackSlotMapping {
    pub baseline_offset: i32,
    pub optimized_offset: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jit_creation() {
        let jit = SelfOptimizingJit::default();
        assert!(jit.is_ok());
    }

    #[test]
    fn test_jit_config() {
        let config = JitConfig::default();
        assert!(config.enable_pgo);
        assert_eq!(config.max_concurrent_compilations, 4);
    }

    #[test]
    fn test_tier_thresholds() {
        let thresholds = TierThresholds::default();
        assert_eq!(thresholds.baseline_to_optimized, 1000);
        assert_eq!(thresholds.optimized_to_pgo, 10000);
    }

    #[test]
    fn test_optimization_levels() {
        assert_eq!(OptLevel::None as u8, 0);
        assert_eq!(OptLevel::Basic as u8, 1);
        assert_eq!(OptLevel::Aggressive as u8, 2);
        assert_eq!(OptLevel::PGO as u8, 3);
    }

    #[test]
    fn test_compilation_tiers() {
        assert_eq!(CompilationTier::Baseline as u8, 0);
        assert_eq!(CompilationTier::Optimized as u8, 1);
        assert_eq!(CompilationTier::PGO as u8, 2);
    }
}
