//! Algebraic Effects System for Naso
//!
//! Implements algebraic effects and handlers, allowing `async`/`try`/`gen`
//! and custom effects to be expressed as first-class language features
//! without colored functions.

use crate::ast::*;
use indexmap::IndexMap;
use std::collections::HashSet;

/// Effect kind classification
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EffectKind {
    /// Async/await effect
    Async,
    /// Error handling effect (try/catch)
    Try,
    /// Generator/yield effect
    Gen,
    /// State effect (get/put)
    State(String),
    /// IO effect
    IO,
    /// Custom user-defined effect
    Custom(String),
    /// Quantum measurement effect
    QuantumMeasure,
    /// Quantum gate effect
    QuantumGate,
    /// Verification effect
    Verify,
}

impl EffectKind {
    pub fn name(&self) -> &str {
        match self {
            EffectKind::Async => "async",
            EffectKind::Try => "try",
            EffectKind::Gen => "gen",
            EffectKind::State(name) => name,
            EffectKind::IO => "io",
            EffectKind::Custom(name) => name,
            EffectKind::QuantumMeasure => "quantum_measure",
            EffectKind::QuantumGate => "quantum_gate",
            EffectKind::Verify => "verify",
        }
    }

    pub fn is_builtin(&self) -> bool {
        matches!(
            self,
            EffectKind::Async | EffectKind::Try | EffectKind::Gen | EffectKind::IO
        )
    }
}

/// Effect signature: operations and their types
#[derive(Debug, Clone)]
pub struct EffectSig {
    pub name: EffectKind,
    pub operations: IndexMap<String, EffectOperation>,
    pub span: Span,
}

/// Individual effect operation
#[derive(Debug, Clone)]
pub struct EffectOperation {
    pub name: String,
    pub params: Vec<Param>,
    pub ret_ty: Type,
    pub is_reversible: bool,
    pub span: Span,
}

/// Effect handler definition
#[derive(Debug, Clone)]
pub struct EffectHandler {
    pub name: Ident,
    pub handled_effects: Vec<EffectKind>,
    pub clauses: Vec<HandlerClause>,
    pub span: Span,
}

/// Handler clause for an effect operation
#[derive(Debug, Clone)]
pub struct HandlerClause {
    pub operation: String,
    pub params: Vec<Param>,
    pub body: Block,
    pub span: Span,
}

/// Effect row for row polymorphism
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectRow {
    pub effects: HashSet<EffectKind>,
    pub is_open: bool, // true = can have more effects (row variable)
}

impl EffectRow {
    pub fn empty() -> Self {
        Self {
            effects: HashSet::new(),
            is_open: false,
        }
    }

    pub fn single(effect: EffectKind) -> Self {
        let mut effects = HashSet::new();
        effects.insert(effect);
        Self {
            effects,
            is_open: false,
        }
    }

    pub fn open() -> Self {
        Self {
            effects: HashSet::new(),
            is_open: true,
        }
    }

    pub fn union(&self, other: &EffectRow) -> EffectRow {
        let mut effects = self.effects.clone();
        effects.extend(other.effects.clone());
        EffectRow {
            effects,
            is_open: self.is_open || other.is_open,
        }
    }

    pub fn contains(&self, effect: &EffectKind) -> bool {
        self.effects.contains(effect)
    }

    pub fn add(&mut self, effect: EffectKind) {
        self.effects.insert(effect);
    }
}

/// Type with effect row
#[derive(Debug, Clone)]
pub struct EffectType {
    pub base_type: Type,
    pub effects: EffectRow,
}

impl EffectType {
    pub fn pure(base_type: Type) -> Self {
        Self {
            base_type,
            effects: EffectRow::empty(),
        }
    }

    pub fn with_effect(base_type: Type, effect: EffectKind) -> Self {
        let mut effects = EffectRow::empty();
        effects.add(effect);
        Self { base_type, effects }
    }

    pub fn with_effects(base_type: Type, effects: EffectRow) -> Self {
        Self { base_type, effects }
    }
}

/// Effect environment for type checking
#[derive(Debug, Default)]
pub struct EffectEnv {
    pub effects: IndexMap<EffectKind, EffectSig>,
    pub handlers: IndexMap<Ident, EffectHandler>,
    pub effect_vars: IndexMap<Ident, EffectRow>, // Row variables for polymorphism
}

impl EffectEnv {
    pub fn new() -> Self {
        let mut env = Self::default();
        env.register_builtin_effects();
        env
    }

    fn register_builtin_effects(&mut self) {
        // Async effect
        let mut async_ops = IndexMap::new();
        async_ops.insert(
            "await".to_string(),
            EffectOperation {
                name: "await".to_string(),
                params: vec![Param {
                    name: Ident::new("future", Span::default()),
                    ty: Type::new(
                        TypeKind::Named(Ident::new("Future", Span::default()), vec![]),
                        Quantity::Many,
                        Span::default(),
                    ),
                    quantity: Quantity::Many,
                    mutability: Mutability::Immutable,
                    span: Span::default(),
                }],
                ret_ty: Type::new(TypeKind::Var(TypeVar(0)), Quantity::Many, Span::default()),
                is_reversible: false,
                span: Span::default(),
            },
        );
        async_ops.insert(
            "spawn".to_string(),
            EffectOperation {
                name: "spawn".to_string(),
                params: vec![Param {
                    name: Ident::new("thunk", Span::default()),
                    ty: Type::new(
                        TypeKind::Function(vec![], Box::new(Type::unit(Span::default()))),
                        Quantity::Many,
                        Span::default(),
                    ),
                    quantity: Quantity::Many,
                    mutability: Mutability::Immutable,
                    span: Span::default(),
                }],
                ret_ty: Type::new(
                    TypeKind::Named(Ident::new("Task", Span::default()), vec![]),
                    Quantity::Many,
                    Span::default(),
                ),
                is_reversible: false,
                span: Span::default(),
            },
        );
        self.effects.insert(
            EffectKind::Async,
            EffectSig {
                name: EffectKind::Async,
                operations: async_ops,
                span: Span::default(),
            },
        );

        // Try effect
        let mut try_ops = IndexMap::new();
        try_ops.insert(
            "throw".to_string(),
            EffectOperation {
                name: "throw".to_string(),
                params: vec![Param {
                    name: Ident::new("error", Span::default()),
                    ty: Type::new(
                        TypeKind::Named(Ident::new("Error", Span::default()), vec![]),
                        Quantity::Many,
                        Span::default(),
                    ),
                    quantity: Quantity::Many,
                    mutability: Mutability::Immutable,
                    span: Span::default(),
                }],
                ret_ty: Type::never(Span::default()),
                is_reversible: false,
                span: Span::default(),
            },
        );
        try_ops.insert(
            "catch".to_string(),
            EffectOperation {
                name: "catch".to_string(),
                params: vec![
                    Param {
                        name: Ident::new("body", Span::default()),
                        ty: Type::new(
                            TypeKind::Function(vec![], Box::new(Type::unit(Span::default()))),
                            Quantity::Many,
                            Span::default(),
                        ),
                        quantity: Quantity::Many,
                        mutability: Mutability::Immutable,
                        span: Span::default(),
                    },
                    Param {
                        name: Ident::new("handler", Span::default()),
                        ty: Type::new(
                            TypeKind::Function(
                                vec![Type::new(
                                    TypeKind::Named(Ident::new("Error", Span::default()), vec![]),
                                    Quantity::Many,
                                    Span::default(),
                                )],
                                Box::new(Type::unit(Span::default())),
                            ),
                            Quantity::Many,
                            Span::default(),
                        ),
                        quantity: Quantity::Many,
                        mutability: Mutability::Immutable,
                        span: Span::default(),
                    },
                ],
                ret_ty: Type::unit(Span::default()),
                is_reversible: false,
                span: Span::default(),
            },
        );
        self.effects.insert(
            EffectKind::Try,
            EffectSig {
                name: EffectKind::Try,
                operations: try_ops,
                span: Span::default(),
            },
        );

        // Gen effect
        let mut gen_ops = IndexMap::new();
        gen_ops.insert(
            "yield".to_string(),
            EffectOperation {
                name: "yield".to_string(),
                params: vec![Param {
                    name: Ident::new("value", Span::default()),
                    ty: Type::new(TypeKind::Var(TypeVar(0)), Quantity::Many, Span::default()),
                    quantity: Quantity::Many,
                    mutability: Mutability::Immutable,
                    span: Span::default(),
                }],
                ret_ty: Type::unit(Span::default()),
                is_reversible: false,
                span: Span::default(),
            },
        );
        self.effects.insert(
            EffectKind::Gen,
            EffectSig {
                name: EffectKind::Gen,
                operations: gen_ops,
                span: Span::default(),
            },
        );

        // IO effect
        let mut io_ops = IndexMap::new();
        io_ops.insert(
            "read".to_string(),
            EffectOperation {
                name: "read".to_string(),
                params: vec![Param {
                    name: Ident::new("buf", Span::default()),
                    ty: Type::new(
                        TypeKind::Array(
                            Box::new(Type::new(TypeKind::UInt, Quantity::Many, Span::default())),
                            None,
                        ),
                        Quantity::One,
                        Span::default(),
                    ),
                    quantity: Quantity::One,
                    mutability: Mutability::InOut,
                    span: Span::default(),
                }],
                ret_ty: Type::new(
                    TypeKind::Named(
                        Ident::new("Result", Span::default()),
                        vec![
                            TypeArg::Type(Type::new(
                                TypeKind::Int,
                                Quantity::Many,
                                Span::default(),
                            )),
                            TypeArg::Type(Type::new(
                                TypeKind::String,
                                Quantity::Many,
                                Span::default(),
                            )),
                        ],
                    ),
                    Quantity::Many,
                    Span::default(),
                ),
                is_reversible: false,
                span: Span::default(),
            },
        );
        io_ops.insert(
            "write".to_string(),
            EffectOperation {
                name: "write".to_string(),
                params: vec![Param {
                    name: Ident::new("buf", Span::default()),
                    ty: Type::new(
                        TypeKind::Array(
                            Box::new(Type::new(TypeKind::UInt, Quantity::Many, Span::default())),
                            None,
                        ),
                        Quantity::Many,
                        Span::default(),
                    ),
                    quantity: Quantity::Many,
                    mutability: Mutability::Immutable,
                    span: Span::default(),
                }],
                ret_ty: Type::new(
                    TypeKind::Named(
                        Ident::new("Result", Span::default()),
                        vec![
                            TypeArg::Type(Type::new(
                                TypeKind::Int,
                                Quantity::Many,
                                Span::default(),
                            )),
                            TypeArg::Type(Type::new(
                                TypeKind::String,
                                Quantity::Many,
                                Span::default(),
                            )),
                        ],
                    ),
                    Quantity::Many,
                    Span::default(),
                ),
                is_reversible: false,
                span: Span::default(),
            },
        );
        self.effects.insert(
            EffectKind::IO,
            EffectSig {
                name: EffectKind::IO,
                operations: io_ops,
                span: Span::default(),
            },
        );

        // Quantum effects
        let mut qm_ops = IndexMap::new();
        qm_ops.insert(
            "measure".to_string(),
            EffectOperation {
                name: "measure".to_string(),
                params: vec![Param {
                    name: Ident::new("qubit", Span::default()),
                    ty: Type::qubit(Span::default()),
                    quantity: Quantity::One,
                    mutability: Mutability::Consume,
                    span: Span::default(),
                }],
                ret_ty: Type::new(TypeKind::Bool, Quantity::Many, Span::default()),
                is_reversible: false,
                span: Span::default(),
            },
        );
        self.effects.insert(
            EffectKind::QuantumMeasure,
            EffectSig {
                name: EffectKind::QuantumMeasure,
                operations: qm_ops,
                span: Span::default(),
            },
        );

        let mut qg_ops = IndexMap::new();
        qg_ops.insert(
            "hadamard".to_string(),
            EffectOperation {
                name: "hadamard".to_string(),
                params: vec![Param {
                    name: Ident::new("qubit", Span::default()),
                    ty: Type::qubit(Span::default()),
                    quantity: Quantity::One,
                    mutability: Mutability::InOut,
                    span: Span::default(),
                }],
                ret_ty: Type::unit(Span::default()),
                is_reversible: true,
                span: Span::default(),
            },
        );
        qg_ops.insert(
            "cnot".to_string(),
            EffectOperation {
                name: "cnot".to_string(),
                params: vec![
                    Param {
                        name: Ident::new("ctrl", Span::default()),
                        ty: Type::qubit(Span::default()),
                        quantity: Quantity::One,
                        mutability: Mutability::InOut,
                        span: Span::default(),
                    },
                    Param {
                        name: Ident::new("target", Span::default()),
                        ty: Type::qubit(Span::default()),
                        quantity: Quantity::One,
                        mutability: Mutability::InOut,
                        span: Span::default(),
                    },
                ],
                ret_ty: Type::unit(Span::default()),
                is_reversible: true,
                span: Span::default(),
            },
        );
        self.effects.insert(
            EffectKind::QuantumGate,
            EffectSig {
                name: EffectKind::QuantumGate,
                operations: qg_ops,
                span: Span::default(),
            },
        );
    }

    pub fn get_effect(&self, kind: &EffectKind) -> Option<&EffectSig> {
        self.effects.get(kind)
    }

    pub fn register_effect(&mut self, sig: EffectSig) {
        self.effects.insert(sig.name.clone(), sig);
    }

    pub fn register_handler(&mut self, handler: EffectHandler) {
        self.handlers.insert(handler.name.clone(), handler);
    }

    pub fn get_handler(&self, name: &Ident) -> Option<&EffectHandler> {
        self.handlers.get(name)
    }
}

/// Effect inference state
#[derive(Debug, Default)]
pub struct EffectInference {
    pub effect_rows: IndexMap<Ident, EffectRow>,
    pub constraints: Vec<EffectConstraint>,
}

/// Effect constraint for inference
#[derive(Debug, Clone)]
pub enum EffectConstraint {
    Subset(EffectRow, EffectRow),                  // row1 ⊆ row2
    Equals(EffectRow, EffectRow),                  // row1 = row2
    Contains(EffectRow, EffectKind),               // row contains effect
    Handle(EffectRow, Vec<EffectKind>, EffectRow), // handle effects in row1 with handlers for row2, result in row3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_effect_kind_names() {
        assert_eq!(EffectKind::Async.name(), "async");
        assert_eq!(EffectKind::Try.name(), "try");
        assert_eq!(EffectKind::Gen.name(), "gen");
        assert_eq!(EffectKind::IO.name(), "io");
        assert_eq!(EffectKind::QuantumMeasure.name(), "quantum_measure");
    }

    #[test]
    fn test_effect_row_operations() {
        let row1 = EffectRow::single(EffectKind::Async);
        let row2 = EffectRow::single(EffectKind::Try);
        let union = row1.union(&row2);
        assert!(union.contains(&EffectKind::Async));
        assert!(union.contains(&EffectKind::Try));
        assert_eq!(union.effects.len(), 2);
    }

    #[test]
    fn test_effect_env_builtin() {
        let env = EffectEnv::new();
        assert!(env.get_effect(&EffectKind::Async).is_some());
        assert!(env.get_effect(&EffectKind::Try).is_some());
        assert!(env.get_effect(&EffectKind::Gen).is_some());
        assert!(env.get_effect(&EffectKind::IO).is_some());
        assert!(env.get_effect(&EffectKind::QuantumMeasure).is_some());
        assert!(env.get_effect(&EffectKind::QuantumGate).is_some());
    }

    #[test]
    fn test_effect_type() {
        let pure = EffectType::pure(Type::unit(Span::default()));
        assert!(pure.effects.effects.is_empty());

        let async_ty = EffectType::with_effect(Type::unit(Span::default()), EffectKind::Async);
        assert!(async_ty.effects.contains(&EffectKind::Async));
    }
}
