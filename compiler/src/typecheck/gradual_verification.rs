//! Gradual Verification Support
//!
//! Provides per-function verification control via `#[verify]` attribute,
//! allowing selective verification of critical paths while skipping boilerplate.

use crate::ast::{Attribute, AttributeArg, Ident, Literal, Span};
use indexmap::IndexMap;
use std::collections::HashSet;

/// Verification level for gradual verification
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VerificationLevel {
    /// No verification (skip entirely)
    None,
    /// Basic type checking only
    #[default]
    Basic,
    /// Full verification with SMT solving
    Full,
    /// Verification with proof generation
    Proof,
    /// Verification with quantum-classical co-verification
    Quantum,
}

/// Verification configuration per function
#[derive(Debug, Clone, Default)]
pub struct VerifyConfig {
    /// Verification level
    pub level: VerificationLevel,
    /// Specific properties to verify
    pub properties: HashSet<VerifyProperty>,
    /// Functions to inline for verification
    pub inline_functions: Vec<Ident>,
    /// Custom SMT tactics
    pub smt_tactics: Vec<String>,
    /// Timeout in seconds
    pub timeout_secs: Option<u64>,
    /// Whether to generate counterexamples
    pub counterexamples: bool,
    /// Verification scope
    pub scope: VerifyScope,
}

/// Specific verification properties
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VerifyProperty {
    /// Memory safety (no leaks, no double-free, no use-after-move)
    MemorySafety,
    /// Linear resource usage (QTT linearity)
    Linearity,
    /// Quantization bounds for sub-byte types
    QuantizationBounds,
    /// Loop invariant preservation
    LoopInvariants,
    /// Termination
    Termination,
    /// Functional correctness (pre/post conditions)
    FunctionalCorrectness,
    /// Quantum circuit correctness
    QuantumCorrectness,
    /// Side-channel resistance (timing, power)
    SideChannelResistance,
    /// Concurrency safety (data races, deadlocks)
    ConcurrencySafety,
    /// Numerical stability
    NumericalStability,
}

impl VerifyProperty {
    pub fn name(&self) -> &'static str {
        match self {
            VerifyProperty::MemorySafety => "memory_safety",
            VerifyProperty::Linearity => "linearity",
            VerifyProperty::QuantizationBounds => "quantization_bounds",
            VerifyProperty::LoopInvariants => "loop_invariants",
            VerifyProperty::Termination => "termination",
            VerifyProperty::FunctionalCorrectness => "functional_correctness",
            VerifyProperty::QuantumCorrectness => "quantum_correctness",
            VerifyProperty::SideChannelResistance => "side_channel_resistance",
            VerifyProperty::ConcurrencySafety => "concurrency_safety",
            VerifyProperty::NumericalStability => "numerical_stability",
        }
    }
}

/// Verification scope
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerifyScope {
    /// Verify only this function
    #[default]
    Function,
    /// Verify this function and all callees
    Recursive,
    /// Verify this function and transitive callees up to depth
    Transitive(u32),
    /// Verify whole module
    Module,
}

/// Verification attribute parser
pub struct VerifyAttributeParser;

impl VerifyAttributeParser {
    /// Parse `#[verify(...)]` attribute into VerifyConfig
    pub fn parse(attr: &Attribute) -> Option<VerifyConfig> {
        if attr.name.name != "verify" {
            return None;
        }

        let mut config = VerifyConfig::default();

        // Parse arguments like: #[verify(level = "full", properties = ["memory_safety", "linearity"])]
        for arg in &attr.args {
            match arg {
                AttributeArg::Ident(ident) => {
                    // Positional string argument - treat as level
                    config.level = Self::parse_level(&ident.name);
                }
                AttributeArg::Literal(Literal::String(s)) => {
                    // Positional string argument - treat as level
                    config.level = Self::parse_level(s);
                }
                AttributeArg::Nested(nested_attr) => {
                    // Named arguments: level = "full", properties = [...]
                    if nested_attr.name.name == "level" {
                        for nested_arg in &nested_attr.args {
                            if let AttributeArg::Literal(Literal::String(level)) = nested_arg {
                                config.level = Self::parse_level(level);
                            }
                        }
                    } else if nested_attr.name.name == "properties" {
                        for nested_arg in &nested_attr.args {
                            if let AttributeArg::Literal(Literal::String(prop)) = nested_arg {
                                config.properties.insert(Self::parse_property(prop));
                            }
                        }
                    } else if nested_attr.name.name == "inline" {
                        for nested_arg in &nested_attr.args {
                            if let AttributeArg::Literal(Literal::String(name)) = nested_arg {
                                config
                                    .inline_functions
                                    .push(Ident::new(name, Span::default()));
                            }
                        }
                    } else if nested_attr.name.name == "smt_tactics" {
                        for nested_arg in &nested_attr.args {
                            if let AttributeArg::Literal(Literal::String(tactic)) = nested_arg {
                                config.smt_tactics.push(tactic.clone());
                            }
                        }
                    } else if nested_attr.name.name == "timeout" {
                        for nested_arg in &nested_attr.args {
                            if let AttributeArg::Literal(Literal::Int(secs)) = nested_arg {
                                config.timeout_secs = Some(*secs as u64);
                            } else if let AttributeArg::Literal(Literal::UInt(secs)) = nested_arg {
                                config.timeout_secs = Some(*secs);
                            }
                        }
                    } else if nested_attr.name.name == "counterexamples" {
                        for nested_arg in &nested_attr.args {
                            if let AttributeArg::Literal(Literal::Bool(enabled)) = nested_arg {
                                config.counterexamples = *enabled;
                            }
                        }
                    } else if nested_attr.name.name == "scope" {
                        for nested_arg in &nested_attr.args {
                            if let AttributeArg::Literal(Literal::String(scope)) = nested_arg {
                                config.scope = Self::parse_scope(scope);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        Some(config)
    }

    fn parse_level(name: &str) -> VerificationLevel {
        match name {
            "none" => VerificationLevel::None,
            "basic" => VerificationLevel::Basic,
            "full" => VerificationLevel::Full,
            "proof" => VerificationLevel::Proof,
            "quantum" => VerificationLevel::Quantum,
            _ => VerificationLevel::Basic,
        }
    }

    fn parse_scope(name: &str) -> VerifyScope {
        match name {
            "function" => VerifyScope::Function,
            "recursive" => VerifyScope::Recursive,
            "module" => VerifyScope::Module,
            _ => VerifyScope::Function,
        }
    }

    fn parse_property(name: &str) -> VerifyProperty {
        match name {
            "memory_safety" => VerifyProperty::MemorySafety,
            "linearity" => VerifyProperty::Linearity,
            "quantization_bounds" => VerifyProperty::QuantizationBounds,
            "loop_invariants" => VerifyProperty::LoopInvariants,
            "termination" => VerifyProperty::Termination,
            "functional_correctness" => VerifyProperty::FunctionalCorrectness,
            "quantum_correctness" => VerifyProperty::QuantumCorrectness,
            "side_channel_resistance" => VerifyProperty::SideChannelResistance,
            "concurrency_safety" => VerifyProperty::ConcurrencySafety,
            "numerical_stability" => VerifyProperty::NumericalStability,
            _ => VerifyProperty::MemorySafety,
        }
    }
}

/// Verification registry for managing per-function configs
#[derive(Debug, Default)]
pub struct VerificationRegistry {
    configs: IndexMap<Ident, VerifyConfig>,
    default_config: VerifyConfig,
    module_level: Option<VerifyConfig>,
}

impl VerificationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a function's verification config
    pub fn register(&mut self, func_name: Ident, config: VerifyConfig) {
        self.configs.insert(func_name, config);
    }

    /// Get config for a function, falling back to defaults
    pub fn get(&self, func_name: &Ident) -> &VerifyConfig {
        self.configs.get(func_name).unwrap_or(&self.default_config)
    }

    /// Set default config for functions without explicit attribute
    pub fn set_default(&mut self, config: VerifyConfig) {
        self.default_config = config;
    }

    /// Set module-level verification config
    pub fn set_module_level(&mut self, config: VerifyConfig) {
        self.module_level = Some(config);
    }

    /// Get module-level config
    pub fn module_level(&self) -> Option<&VerifyConfig> {
        self.module_level.as_ref()
    }

    /// Check if a function should be verified at a given level
    pub fn should_verify(&self, func_name: &Ident, level: VerificationLevel) -> bool {
        let config = self.get(func_name);
        matches!(
            (config.level, level),
            (VerificationLevel::Full, VerificationLevel::Full)
                | (VerificationLevel::Proof, VerificationLevel::Proof)
                | (VerificationLevel::Quantum, VerificationLevel::Quantum)
                | (VerificationLevel::Basic, VerificationLevel::Basic)
        ) || config.level as u8 >= level as u8
    }

    /// Get all functions that should be verified at a level
    pub fn functions_at_level(&self, level: VerificationLevel) -> Vec<&Ident> {
        self.configs
            .iter()
            .filter(|(_, config)| config.level as u8 >= level as u8)
            .map(|(name, _)| name)
            .collect()
    }
}

/// Verification result for a function
#[derive(Debug, Clone)]
pub struct VerificationResult {
    pub function: Ident,
    pub level: VerificationLevel,
    pub properties_verified: Vec<VerifyProperty>,
    pub properties_failed: Vec<(VerifyProperty, String)>,
    pub smt_time_ms: u64,
    pub counterexample: Option<String>,
    pub success: bool,
}

impl VerificationResult {
    pub fn success(function: Ident, level: VerificationLevel) -> Self {
        Self {
            function,
            level,
            properties_verified: Vec::new(),
            properties_failed: Vec::new(),
            smt_time_ms: 0,
            counterexample: None,
            success: true,
        }
    }

    pub fn failure(
        function: Ident,
        level: VerificationLevel,
        prop: VerifyProperty,
        msg: String,
    ) -> Self {
        Self {
            function,
            level,
            properties_verified: Vec::new(),
            properties_failed: vec![(prop, msg)],
            smt_time_ms: 0,
            counterexample: None,
            success: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_verification_levels() {
        assert_eq!(VerificationLevel::None as u8, 0);
        assert_eq!(VerificationLevel::Basic as u8, 1);
        assert_eq!(VerificationLevel::Full as u8, 2);
        assert_eq!(VerificationLevel::Proof as u8, 3);
        assert_eq!(VerificationLevel::Quantum as u8, 4);
    }

    #[test]
    fn test_verify_config_default() {
        let config = VerifyConfig::default();
        assert_eq!(config.level, VerificationLevel::Basic);
        assert!(config.properties.is_empty());
        assert_eq!(config.scope, VerifyScope::Function);
    }

    #[test]
    fn test_verification_registry() {
        let mut registry = VerificationRegistry::new();
        let func = Ident::new("test_fn", Span::default());
        let config = VerifyConfig {
            level: VerificationLevel::Full,
            ..Default::default()
        };
        registry.register(func.clone(), config);
        assert!(registry.should_verify(&func, VerificationLevel::Full));
        assert!(registry.should_verify(&func, VerificationLevel::Basic));
        assert!(!registry.should_verify(&func, VerificationLevel::Proof));
    }
}
