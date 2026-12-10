//! Dependent Type Erasure
//!
//! Compiles dependent types by erasing proofs at runtime,
//! optionally generating runtime checks for verified properties.
//! Supports 4 erasure modes: EraseAll, EraseIrrelevant, RuntimeCheck, Hybrid.

use crate::ast::{Attribute, AttributeArg, Ident, Literal, Quantity, Span, Type};
use indexmap::IndexMap;
use std::collections::HashMap;

/// Erasure mode for dependent types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[derive(Default)]
pub enum ErasureMode {
    /// Erase all proof terms completely (unsafe, fastest)
    EraseAll,
    /// Erase only computationally irrelevant proofs (safe)
    EraseIrrelevant,
    /// Keep proofs as runtime checks (slowest, most debuggable)
    RuntimeCheck,
    /// Hybrid: erase irrelevant, check relevant at runtime
    #[default]
    Hybrid,
}

impl Default for ErasureMode {
    fn default() -> Self {
        ErasureMode::Hybrid
    }
}

/// Dependent type with proof obligations
#[derive(Debug, Clone)]
pub struct DependentType {
    /// The underlying type
    pub ty: Type,
    /// Proof obligations that must be satisfied
    pub obligations: Vec<ProofObligation>,
    /// How to handle proof obligations at runtime
    pub erasure: ErasureMode,
}

/// Proof obligation from dependent type
#[derive(Debug, Clone)]
pub struct ProofObligation {
    /// Unique ID for this obligation
    pub id: ProofId,
    /// The type this proof proves
    pub proof_ty: Type,
    /// The proof term (if available)
    pub proof_term: Option<ProofTerm>,
    /// Whether this proof is computationally relevant
    pub is_relevant: bool,
    /// Kind of proof (precondition, postcondition, invariant, etc.)
    pub kind: ProofKind,
}

/// Proof identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProofId(pub u64);

/// Proof term representation
#[derive(Debug, Clone)]
pub enum ProofTerm {
    /// Axiom (trusted, no proof)
    Axiom,
    /// Computed proof term
    Computed(Type),
    /// Reference to another proof
    Ref(ProofId),
    /// Proof by reflection
    Reflection(String),
}

/// Kind of proof obligation
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofKind {
    /// Precondition proof
    Precondition,
    /// Postcondition proof
    Postcondition,
    /// Loop invariant
    LoopInvariant,
    /// Type class constraint
    TypeClass,
    /// Quantization bound
    QuantizationBound,
    /// Linearity proof
    Linearity,
    /// Custom proof
    Custom,
}

/// Erasure configuration attribute
#[derive(Debug, Clone, Default)]
pub struct ErasureAttribute {
    pub mode: ErasureMode,
    pub properties: Vec<String>,
}

impl ErasureAttribute {
    pub fn from_attribute(attr: &Attribute) -> Option<Self> {
        if attr.name.name != "erase" && attr.name.name != "erasure" {
            return None;
        }

        let mut mode = ErasureMode::default();
        let mut properties = Vec::new();

        for arg in &attr.args {
            match arg {
                AttributeArg::Ident(ident) => {
                    // Positional argument - could be mode
                    mode = Self::parse_mode(&ident.name);
                }
                AttributeArg::Literal(Literal::String(s)) => {
                    // Positional string argument - could be mode
                    mode = Self::parse_mode(s);
                }
                AttributeArg::Nested(nested_attr) => {
                    // Named arguments: mode = "hybrid", properties = [...]
                    if nested_attr.name.name == "mode" {
                        for nested_arg in &nested_attr.args {
                            if let AttributeArg::Literal(Literal::String(m)) = nested_arg {
                                mode = Self::parse_mode(m);
                            }
                        }
                    } else if nested_attr.name.name == "properties" {
                        for nested_arg in &nested_attr.args {
                            if let AttributeArg::Literal(Literal::String(prop)) = nested_arg {
                                properties.push(prop.clone());
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        Some(Self { mode, properties })
    }

    fn parse_mode(name: &str) -> ErasureMode {
        match name {
            "erase_all" => ErasureMode::EraseAll,
            "erase_irrelevant" => ErasureMode::EraseIrrelevant,
            "runtime_check" => ErasureMode::RuntimeCheck,
            "hybrid" => ErasureMode::Hybrid,
            _ => ErasureMode::default(),
        }
    }
}

/// Result of dependent type erasure
#[derive(Debug, Clone)]
pub struct ErasureResult {
    /// The erased type (without proof obligations)
    pub erased_type: Type,
    /// Runtime checks that must be inserted
    pub runtime_checks: Vec<RuntimeCheck>,
    /// Proofs that are kept (not erased)
    pub kept_proofs: Vec<KeptProof>,
    /// Whether erasure was successful
    pub success: bool,
}

/// Runtime check generated from proof obligation
#[derive(Debug, Clone)]
pub struct RuntimeCheck {
    /// The obligation this check corresponds to
    pub obligation_id: ProofId,
    /// The condition to check at runtime
    pub condition: Type,
    /// Error message if check fails
    pub error_msg: String,
    /// Whether check is in a hot path
    pub is_hot: bool,
}

/// Proof that is kept (not erased)
#[derive(Debug, Clone)]
pub struct KeptProof {
    pub obligation_id: ProofId,
    pub proof_term: ProofTerm,
    pub reason: String, // Why this proof was kept
}

/// Relevance analyzer for proofs
pub struct RelevanceAnalyzer {
    relevant_types: HashMap<String, bool>,
}

impl RelevanceAnalyzer {
    pub fn new() -> Self {
        let mut relevant = HashMap::new();
        // Types that are typically relevant
        relevant.insert("Fin".to_string(), true);
        relevant.insert("Vec".to_string(), true);
        relevant.insert("Array".to_string(), true);
        relevant.insert("Proof".to_string(), false); // Proof types are usually irrelevant
        relevant.insert("Prop".to_string(), false);
        Self {
            relevant_types: relevant,
        }
    }

    pub fn is_relevant(&self, ty: &Type) -> bool {
        match &ty.kind {
            crate::ast::TypeKind::Named(name, _) => {
                self.relevant_types.get(&name.name).copied().unwrap_or(true)
            }
            _ => true,
        }
    }

    pub fn mark_relevant(&mut self, name: String, relevant: bool) {
        self.relevant_types.insert(name, relevant);
    }
}

impl Default for RelevanceAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

/// Dependent type eraser
pub struct DependentTypeEraser {
    #[allow(dead_code)]
    analyzer: RelevanceAnalyzer,
    #[allow(dead_code)]
    next_proof_id: u64,
}

impl DependentTypeEraser {
    pub fn new() -> Self {
        Self {
            analyzer: RelevanceAnalyzer::new(),
            next_proof_id: 0,
        }
    }

    pub fn erase(&mut self, dep_ty: &DependentType) -> ErasureResult {
        let mut runtime_checks = Vec::new();
        let mut kept_proofs = Vec::new();

        for obligation in &dep_ty.obligations {
            let should_check = match dep_ty.erasure {
                ErasureMode::EraseAll => false,
                ErasureMode::EraseIrrelevant => obligation.is_relevant,
                ErasureMode::RuntimeCheck => true,
                ErasureMode::Hybrid => obligation.is_relevant,
            };

            if should_check {
                runtime_checks.push(RuntimeCheck {
                    obligation_id: obligation.id,
                    condition: obligation.proof_ty.clone(),
                    error_msg: format!("Proof obligation failed: {:?}", obligation.kind),
                    is_hot: false,
                });
            } else if let Some(proof) = &obligation.proof_term {
                kept_proofs.push(KeptProof {
                    obligation_id: obligation.id,
                    proof_term: proof.clone(),
                    reason: format!("Proof kept for {:?}", obligation.kind),
                });
            }
        }

        ErasureResult {
            erased_type: dep_ty.ty.clone(),
            runtime_checks,
            kept_proofs,
            success: true,
        }
    }

    #[allow(dead_code)]
    fn fresh_proof_id(&mut self) -> ProofId {
        let id = ProofId(self.next_proof_id);
        self.next_proof_id += 1;
        id
    }
}

impl Default for DependentTypeEraser {
    fn default() -> Self {
        Self::new()
    }
}

/// Proof checker for runtime validation
pub struct ProofChecker {
    checks: Vec<RuntimeCheck>,
}

impl ProofChecker {
    pub fn new(checks: Vec<RuntimeCheck>) -> Self {
        Self { checks }
    }

    /// Check all proof obligations at runtime
    pub fn check_all(&self) -> Result<(), String> {
        for check in &self.checks {
            if !self.eval_condition(&check.condition) {
                return Err(check.error_msg.clone());
            }
        }
        Ok(())
    }

    fn eval_condition(&self, _condition: &Type) -> bool {
        // In real implementation, this would evaluate the condition
        // For now, assume all checks pass
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_erasure_modes() {
        assert_eq!(ErasureMode::EraseAll as u8, 0);
        assert_eq!(ErasureMode::EraseIrrelevant as u8, 1);
        assert_eq!(ErasureMode::RuntimeCheck as u8, 2);
        assert_eq!(ErasureMode::Hybrid as u8, 3);
    }

    #[test]
    fn test_dependent_type_eraser() {
        let mut eraser = DependentTypeEraser::default();
        let dep_ty = DependentType {
            ty: Type::unit(Span::default()),
            obligations: vec![],
            erasure: ErasureMode::EraseAll,
        };
        let result = eraser.erase(&dep_ty);
        assert!(result.runtime_checks.is_empty());
        assert!(result.kept_proofs.is_empty());
    }

    #[test]
    fn test_relevance_analyzer() {
        let mut analyzer = RelevanceAnalyzer::new();
        let fin_type = Type::new(
            crate::ast::TypeKind::Named(Ident::new("Fin", Span::default()), vec![]),
            Quantity::Many,
            Span::default(),
        );
        assert!(analyzer.is_relevant(&fin_type));
    }
}
