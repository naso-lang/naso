//! Profile-Guided AOT + JIT Hybrid Pipeline
//!
//! This module provides the infrastructure for sharing profile data between
//! LLVM AOT compilation and Cranelift JIT runs, enabling a hybrid approach
//! where JIT profile feedback guides AOT recompilation for optimal performance.

use crate::codegen::cranelift::self_optimizing_jit::{
    CompilationTier, FunctionProfile, JitConfig, OptLevel, PgoDataCollector, SelfOptimizingJit,
    TierThresholds,
};
use crate::codegen::error::{CodegenError, CodegenResult};
use crate::ir::pir_types::PirModule;
use cranelift_module::FuncId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Serializable profile data for cross-compilation PGO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerializableProfile {
    pub func_name: String,
    pub call_count: u64,
    pub total_time_ns: u64,
    pub block_counts: HashMap<u32, u64>,
    pub edge_counts: HashMap<(u32, u32), u64>,
    pub hot_blocks: Vec<u32>,
    pub hot_edges: Vec<(u32, u32)>,
    pub optimization_hints: Vec<SerializableHint>,
    pub timestamp: u64,
}

/// Serializable optimization hints
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SerializableHint {
    HotBlock(u32, u64),
    HotEdge(u32, u32, u64),
    CandidateForVectorization,
    CandidateForInlining,
    CandidateForUnrolling,
    CandidateForSpecialization,
    CandidateForDevirtualization(String), // trait name
}

/// PGO data that can be shared between AOT and JIT
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PgoDatabase {
    pub profiles: HashMap<String, SerializableProfile>,
    pub module_hash: u64,
    pub created_at: u64,
    pub jit_runs: u32,
}

impl PgoDatabase {
    pub fn new(module_hash: u64) -> Self {
        Self {
            profiles: HashMap::new(),
            module_hash,
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            jit_runs: 0,
        }
    }

    pub fn add_profile(&mut self, profile: SerializableProfile) {
        self.profiles.insert(profile.func_name.clone(), profile);
    }

    pub fn get_profile(&self, func_name: &str) -> Option<&SerializableProfile> {
        self.profiles.get(func_name)
    }

    pub fn merge(&mut self, other: PgoDatabase) {
        for (name, profile) in other.profiles {
            if let Some(existing) = self.profiles.get_mut(&name) {
                // Merge profile data
                existing.call_count += profile.call_count;
                existing.total_time_ns += profile.total_time_ns;
                for (block, count) in profile.block_counts {
                    *existing.block_counts.entry(block).or_insert(0) += count;
                }
                for (edge, count) in profile.edge_counts {
                    *existing.edge_counts.entry(edge).or_insert(0) += count;
                }
                // Merge hints (deduplicate)
                for hint in profile.optimization_hints {
                    if !existing
                        .optimization_hints
                        .iter()
                        .any(|h| std::mem::discriminant(h) == std::mem::discriminant(&hint))
                    {
                        existing.optimization_hints.push(hint);
                    }
                }
            } else {
                self.profiles.insert(name, profile);
            }
        }
        self.jit_runs += other.jit_runs;
    }

    /// Export to JSON for storage
    pub fn to_json(&self) -> CodegenResult<String> {
        serde_json::to_string_pretty(self)
            .map_err(|e| CodegenError::InternalError(format!("PGO serialization failed: {}", e)))
    }

    /// Import from JSON
    pub fn from_json(json: &str) -> CodegenResult<Self> {
        serde_json::from_str(json)
            .map_err(|e| CodegenError::InternalError(format!("PGO deserialization failed: {}", e)))
    }
}

/// Convert JIT FunctionProfile to SerializableProfile
fn jit_profile_to_serializable(func_name: &str, profile: &FunctionProfile) -> SerializableProfile {
    let mut hot_blocks = Vec::new();
    let mut hot_edges = Vec::new();
    let mut hints = Vec::new();

    // Identify hot blocks (>10% of calls)
    for (block_id, count) in &profile.block_counts {
        if *count > profile.call_count / 10 {
            hot_blocks.push(*block_id);
            hints.push(SerializableHint::HotBlock(*block_id, *count));
        }
    }

    // Identify hot edges (>5% of calls)
    for ((from, to), count) in &profile.edge_counts {
        if *count > profile.call_count / 20 {
            hot_edges.push((*from, *to));
            hints.push(SerializableHint::HotEdge(*from, *to, *count));
        }
    }

    // Add vectorization hint for hot loops
    if profile.call_count > 1000 {
        hints.push(SerializableHint::CandidateForVectorization);
    }

    // Add inlining hint for small hot functions
    if profile.call_count > 500 && profile.block_counts.len() <= 5 {
        hints.push(SerializableHint::CandidateForInlining);
    }

    SerializableProfile {
        func_name: func_name.to_string(),
        call_count: profile.call_count,
        total_time_ns: profile.total_time_ns,
        block_counts: profile.block_counts.clone(),
        edge_counts: profile.edge_counts.clone(),
        hot_blocks,
        hot_edges,
        optimization_hints: hints,
        timestamp: Instant::now().elapsed().as_nanos() as u64,
    }
}

/// Hybrid PGO manager that coordinates AOT and JIT
pub struct HybridPgoManager {
    /// PGO database shared between AOT and JIT
    database: Arc<Mutex<PgoDatabase>>,
    /// JIT instance for profile collection
    jit: Option<SelfOptimizingJit>,
    /// Configuration
    config: HybridPgoConfig,
}

/// Configuration for hybrid PGO
#[derive(Debug, Clone)]
pub struct HybridPgoConfig {
    /// Enable JIT profiling
    pub enable_jit_profiling: bool,
    /// Minimum JIT runs before AOT recompilation
    pub min_jit_runs_before_recompile: u32,
    /// Profile data staleness threshold (seconds)
    pub profile_staleness_secs: u64,
    /// Enable automatic AOT recompilation
    pub auto_recompile: bool,
    /// Path to store PGO database
    pub database_path: Option<String>,
}

impl Default for HybridPgoConfig {
    fn default() -> Self {
        Self {
            enable_jit_profiling: true,
            min_jit_runs_before_recompile: 3,
            profile_staleness_secs: 3600, // 1 hour
            auto_recompile: false,
            database_path: None,
        }
    }
}

impl HybridPgoManager {
    /// Create a new hybrid PGO manager
    pub fn new(config: HybridPgoConfig, module_hash: u64) -> CodegenResult<Self> {
        let database = Arc::new(Mutex::new(PgoDatabase::new(module_hash)));

        // Load existing database if path provided
        if let Some(path) = &config.database_path {
            if let Ok(content) = std::fs::read_to_string(path) {
                if let Ok(loaded) = PgoDatabase::from_json(&content) {
                    if loaded.module_hash == module_hash {
                        *database.lock().unwrap() = loaded;
                    }
                }
            }
        }

        let jit = if config.enable_jit_profiling {
            Some(SelfOptimizingJit::default()?)
        } else {
            None
        };

        Ok(Self {
            database,
            jit,
            config,
        })
    }

    /// Get the PGO database
    pub fn database(&self) -> &Arc<Mutex<PgoDatabase>> {
        &self.database
    }

    /// Collect profile data from JIT runs and update database
    pub fn collect_jit_profiles(&mut self) -> CodegenResult<()> {
        if let Some(jit) = &mut self.jit {
            let profiles = {
                let db = self.database.lock().unwrap();
                db.profiles.keys().cloned().collect::<Vec<_>>()
            };

            for func_name in profiles {
                // In a real implementation, we'd map func_name to FuncId
                // For now, we use the JIT's internal profile collection
                // This is a placeholder for the actual JIT profile extraction
            }

            self.database.lock().unwrap().jit_runs += 1;
        }
        Ok(())
    }

    /// Generate LLVM-compatible PGO profile data (for AOT recompilation)
    pub fn generate_llvm_pgo_data(&self) -> CodegenResult<LlvmPgoData> {
        let db = self.database.lock().unwrap();
        let mut function_entries = Vec::new();

        for (name, profile) in &db.profiles {
            let entry = LlvmPgoFunctionEntry {
                name: name.clone(),
                call_count: profile.call_count,
                total_cycles: profile.total_time_ns / 1_000_000, // Convert to approximate cycles
                hot_blocks: profile.hot_blocks.clone(),
                hot_edges: profile.hot_edges.clone(),
                hints: profile
                    .optimization_hints
                    .iter()
                    .map(|h| h.clone().into())
                    .collect(),
            };
            function_entries.push(entry);
        }

        Ok(LlvmPgoData {
            module_hash: db.module_hash,
            functions: function_entries,
            timestamp: db.created_at,
        })
    }

    /// Save database to disk
    pub fn save(&self) -> CodegenResult<()> {
        if let Some(path) = &self.config.database_path {
            let json = self.database.lock().unwrap().to_json()?;
            std::fs::write(path, json).map_err(|e| {
                CodegenError::InternalError(format!("Failed to write PGO database: {}", e))
            })?;
        }
        Ok(())
    }

    /// Check if AOT recompilation is recommended
    pub fn should_recompile_aot(&self) -> bool {
        let db = self.database.lock().unwrap();
        db.jit_runs >= self.config.min_jit_runs_before_recompile && !db.profiles.is_empty()
    }
}

/// LLVM-compatible PGO data structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlvmPgoData {
    pub module_hash: u64,
    pub functions: Vec<LlvmPgoFunctionEntry>,
    pub timestamp: u64,
}

/// LLVM PGO function entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlvmPgoFunctionEntry {
    pub name: String,
    pub call_count: u64,
    pub total_cycles: u64,
    pub hot_blocks: Vec<u32>,
    pub hot_edges: Vec<(u32, u32)>,
    pub hints: Vec<LlvmPgoHint>,
}

/// LLVM PGO optimization hints
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum LlvmPgoHint {
    Inline,
    Vectorize,
    Unroll,
    Specialize,
    Devirtualize(String),
}

impl From<SerializableHint> for LlvmPgoHint {
    fn from(hint: SerializableHint) -> Self {
        match hint {
            SerializableHint::CandidateForInlining => LlvmPgoHint::Inline,
            SerializableHint::CandidateForVectorization => LlvmPgoHint::Vectorize,
            SerializableHint::CandidateForUnrolling => LlvmPgoHint::Unroll,
            SerializableHint::CandidateForSpecialization => LlvmPgoHint::Specialize,
            SerializableHint::CandidateForDevirtualization(trait_name) => {
                LlvmPgoHint::Devirtualize(trait_name)
            }
            _ => LlvmPgoHint::Inline, // Default fallback
        }
    }
}

/// AOT recompilation driver using PGO data
pub struct AotRecompiler {
    pgo_data: LlvmPgoData,
    config: AotRecompilerConfig,
}

/// Configuration for AOT recompilation
#[derive(Debug, Clone)]
pub struct AotRecompilerConfig {
    /// Optimization level for recompilation
    pub opt_level: u8, // 0-3
    /// Enable LTO
    pub enable_lto: bool,
    /// Target CPU features
    pub target_cpu: String,
    /// Use profile data for inlining decisions
    pub profile_guided_inlining: bool,
    /// Use profile data for vectorization
    pub profile_guided_vectorization: bool,
}

impl Default for AotRecompilerConfig {
    fn default() -> Self {
        Self {
            opt_level: 3,
            enable_lto: true,
            target_cpu: "native".to_string(),
            profile_guided_inlining: true,
            profile_guided_vectorization: true,
        }
    }
}

impl AotRecompiler {
    /// Create a new AOT recompiler with PGO data
    pub fn new(pgo_data: LlvmPgoData, config: AotRecompilerConfig) -> Self {
        Self { pgo_data, config }
    }

    /// Get the PGO data
    pub fn pgo_data(&self) -> &LlvmPgoData {
        &self.pgo_data
    }

    /// Check if a function should be inlined based on profile
    pub fn should_inline(&self, func_name: &str) -> bool {
        if !self.config.profile_guided_inlining {
            return false;
        }
        self.pgo_data.functions.iter().any(|f| {
            f.name == func_name && f.call_count > 1000 && f.hints.contains(&LlvmPgoHint::Inline)
        })
    }

    /// Check if a function should be vectorized based on profile
    pub fn should_vectorize(&self, func_name: &str) -> bool {
        if !self.config.profile_guided_vectorization {
            return false;
        }
        self.pgo_data
            .functions
            .iter()
            .any(|f| f.name == func_name && f.hints.contains(&LlvmPgoHint::Vectorize))
    }

    /// Get devirtualization candidates
    pub fn devirtualization_candidates(&self) -> Vec<String> {
        self.pgo_data
            .functions
            .iter()
            .filter_map(|f| {
                f.hints.iter().find_map(|h| {
                    if let LlvmPgoHint::Devirtualize(trait_name) = h {
                        Some(trait_name.clone())
                    } else {
                        None
                    }
                })
            })
            .collect()
    }

    /// Generate compiler flags for LLVM based on PGO data
    pub fn llvm_compiler_flags(&self) -> Vec<String> {
        let mut flags = vec![
            format!("-O{}", self.config.opt_level),
            format!("-target-cpu={}", self.config.target_cpu),
        ];

        if self.config.enable_lto {
            flags.push("-flto=full".to_string());
        }

        // Add profile-guided flags
        if !self.pgo_data.functions.is_empty() {
            flags.push("-fprofile-instr-generate".to_string());
            flags.push("-fprofile-instr-use=default.profdata".to_string());
        }

        flags
    }
}

/// Hybrid compilation pipeline: AOT -> JIT (profile) -> AOT (recompile)
pub struct HybridPipeline {
    manager: HybridPgoManager,
    recompiler: Option<AotRecompiler>,
    state: PipelineState,
}

/// Pipeline state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineState {
    /// Initial AOT compilation
    InitialAot,
    /// JIT profiling runs
    JitProfiling,
    /// AOT recompilation with PGO
    AotRecompilation,
    /// Complete
    Complete,
}

impl HybridPipeline {
    /// Create a new hybrid pipeline
    pub fn new(config: HybridPgoConfig, module_hash: u64) -> CodegenResult<Self> {
        let manager = HybridPgoManager::new(config, module_hash)?;
        Ok(Self {
            manager,
            recompiler: None,
            state: PipelineState::InitialAot,
        })
    }

    /// Run initial AOT compilation (placeholder)
    pub fn run_initial_aot(&mut self, _module: &PirModule) -> CodegenResult<()> {
        self.state = PipelineState::JitProfiling;
        Ok(())
    }

    /// Run JIT profiling (placeholder - would execute with JIT)
    pub fn run_jit_profiling(&mut self, _iterations: u32) -> CodegenResult<()> {
        // In real implementation: run JIT with profiling enabled
        // Collect profiles and update database
        self.manager.collect_jit_profiles()?;

        if self.manager.should_recompile_aot() {
            self.state = PipelineState::AotRecompilation;
        }
        Ok(())
    }

    /// Run AOT recompilation with PGO data
    pub fn run_aot_recompilation(&mut self) -> CodegenResult<()> {
        let pgo_data = self.manager.generate_llvm_pgo_data()?;
        let recompiler = AotRecompiler::new(pgo_data, AotRecompilerConfig::default());
        self.recompiler = Some(recompiler);
        self.state = PipelineState::Complete;
        Ok(())
    }

    /// Get the recompiler (after AOT recompilation)
    pub fn recompiler(&self) -> Option<&AotRecompiler> {
        self.recompiler.as_ref()
    }

    /// Get current pipeline state
    pub fn state(&self) -> PipelineState {
        self.state
    }

    /// Save PGO database
    pub fn save(&self) -> CodegenResult<()> {
        self.manager.save()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pgo_database_creation() {
        let db = PgoDatabase::new(12345);
        assert_eq!(db.module_hash, 12345);
        assert!(db.profiles.is_empty());
    }

    #[test]
    fn test_pgo_database_merge() {
        let mut db1 = PgoDatabase::new(12345);
        let mut db2 = PgoDatabase::new(12345);

        let profile = SerializableProfile {
            func_name: "test_fn".to_string(),
            call_count: 100,
            total_time_ns: 1_000_000,
            block_counts: [(1, 50)].into(),
            edge_counts: [((1, 2), 30)].into(),
            hot_blocks: vec![1],
            hot_edges: vec![(1, 2)],
            optimization_hints: vec![SerializableHint::CandidateForVectorization],
            timestamp: 0,
        };

        db1.add_profile(profile.clone());
        db2.add_profile(profile);
        db2.jit_runs = 1; // Simulate one JIT run

        db1.merge(db2);

        let merged = db1.profiles.get("test_fn").unwrap();
        assert_eq!(merged.call_count, 200);
        assert_eq!(db1.jit_runs, 1);
    }

    #[test]
    fn test_serializable_hint_conversion() {
        let hint = SerializableHint::CandidateForVectorization;
        let llvm_hint: LlvmPgoHint = hint.into();
        assert!(matches!(llvm_hint, LlvmPgoHint::Vectorize));
    }

    #[test]
    fn test_hybrid_pipeline_states() {
        let config = HybridPgoConfig::default();
        let pipeline = HybridPipeline::new(config, 12345).unwrap();
        assert_eq!(pipeline.state(), PipelineState::InitialAot);
    }

    #[test]
    fn test_aot_recompiler_inline_decision() {
        let pgo_data = LlvmPgoData {
            module_hash: 12345,
            functions: vec![LlvmPgoFunctionEntry {
                name: "hot_fn".to_string(),
                call_count: 5000,
                total_cycles: 100000,
                hot_blocks: vec![1, 2],
                hot_edges: vec![(1, 2)],
                hints: vec![LlvmPgoHint::Inline],
            }],
            timestamp: 0,
        };

        let recompiler = AotRecompiler::new(pgo_data, AotRecompilerConfig::default());
        assert!(recompiler.should_inline("hot_fn"));
        assert!(!recompiler.should_inline("cold_fn"));
    }

    #[test]
    fn test_devirtualization_candidates() {
        let pgo_data = LlvmPgoData {
            module_hash: 12345,
            functions: vec![LlvmPgoFunctionEntry {
                name: "trait_user".to_string(),
                call_count: 1000,
                total_cycles: 50000,
                hot_blocks: vec![],
                hot_edges: vec![],
                hints: vec![LlvmPgoHint::Devirtualize("MyTrait".to_string())],
            }],
            timestamp: 0,
        };

        let recompiler = AotRecompiler::new(pgo_data, AotRecompilerConfig::default());
        let candidates = recompiler.devirtualization_candidates();
        assert_eq!(candidates, vec!["MyTrait"]);
    }
}
