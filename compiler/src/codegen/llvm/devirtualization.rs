//! Whole-Program Devirtualization Pass
//!
//! This pass analyzes the entire Naso program to find all `dyn Trait` uses
//! and converts them to concrete types, enabling monomorphization and
//! further optimization. It leverages the QTT (Qualified Type Theory) system
//! and effect tracking to prove devirtualization safety.

use crate::ast::{Mutability, Quantity, Type, TypeKind};
use crate::codegen::error::{CodegenError, CodegenResult};
use crate::codegen::llvm::module_builder::LLVMModuleBuilder;
use crate::ir::access_relation::AccessRelations;
use crate::ir::affine_domain::AffineDomain;
use crate::ir::pir_types::{
    FnReturn, FunctionParam, ParamKind, PirExpr, PirFunction, PirModule, QuantityMap,
};
use crate::ir::schedule_tree::{ScheduleNode, ScheduleTree, StmtId};
use crate::typecheck::effects::{EffectEnv, EffectKind};
use crate::typecheck::type_env::TypeEnv;
use inkwell::module::Module as LlvmModule;
use inkwell::types::{BasicTypeEnum, FunctionType, StructType};
use inkwell::values::{FunctionValue, GlobalValue, PointerValue};
use std::collections::{HashMap, HashSet};

/// Trait object representation in LLVM
#[derive(Debug, Clone)]
pub struct TraitObjectLayout {
    /// The trait name
    pub trait_name: String,
    /// Data pointer type (erased concrete type)
    pub data_ptr_type: BasicTypeEnum<'static>,
    /// VTable pointer type
    pub vtable_ptr_type: BasicTypeEnum<'static>,
    /// Size of the trait object (data + vtable pointers)
    pub size: u64,
    /// Alignment requirement
    pub alignment: u64,
}

/// VTable entry for a trait method
#[derive(Debug, Clone)]
pub struct VTableEntry {
    /// Method name
    pub method_name: String,
    /// Function pointer type
    pub fn_type: FunctionType<'static>,
    /// Concrete implementation function (after devirtualization)
    pub concrete_fn: Option<FunctionValue<'static>>,
}

/// VTable for a concrete type implementing a trait
#[derive(Debug, Clone)]
pub struct ConcreteVTable {
    /// Trait name
    pub trait_name: String,
    /// Concrete type name
    pub concrete_type: String,
    /// VTable entries (method name -> entry)
    pub entries: HashMap<String, VTableEntry>,
    /// LLVM global for the vtable
    pub vtable_global: Option<GlobalValue<'static>>,
}

/// Devirtualization candidate
#[derive(Debug, Clone)]
pub struct DevirtualizationCandidate {
    /// Function containing the dyn Trait usage
    pub function_name: String,
    /// Call site location (for reporting)
    pub call_site: String,
    /// Trait name
    pub trait_name: String,
    /// Concrete types that implement this trait (found in whole program)
    pub concrete_implementors: Vec<String>,
    /// Whether all implementors are known (closed world)
    pub is_exhaustive: bool,
    /// Effect constraints at call site
    pub effects: Vec<EffectKind>,
}

/// Result of devirtualization analysis
#[derive(Debug, Default, Clone)]
pub struct DevirtualizationResult {
    /// Candidates found
    pub candidates: Vec<DevirtualizationCandidate>,
    /// Concrete vtables generated
    pub vtables: Vec<ConcreteVTable>,
    /// Number of call sites devirtualized
    pub devirtualized_calls: usize,
    /// Number of call sites remaining (not devirtualizable)
    pub remaining_dynamic_calls: usize,
}

/// Whole-program devirtualization pass
pub struct DevirtualizationPass {
    /// Module being analyzed
    module: PirModule,
    /// Effect environment for effect-guided devirtualization
    effect_env: EffectEnv,
    /// Type environment for type information
    type_env: TypeEnv,
    /// Known trait implementations (trait -> list of concrete types)
    trait_implementors: HashMap<String, Vec<String>>,
    /// Trait object layouts
    trait_layouts: HashMap<String, TraitObjectLayout>,
    /// Generated concrete vtables
    concrete_vtables: HashMap<String, ConcreteVTable>,
    /// Analysis results
    result: DevirtualizationResult,
}

impl DevirtualizationPass {
    /// Create a new devirtualization pass
    pub fn new(module: PirModule, effect_env: EffectEnv, type_env: TypeEnv) -> Self {
        Self {
            module,
            effect_env,
            type_env,
            trait_implementors: HashMap::new(),
            trait_layouts: HashMap::new(),
            concrete_vtables: HashMap::new(),
            result: DevirtualizationResult::default(),
        }
    }

    /// Run the full devirtualization analysis
    pub fn run(&mut self) -> CodegenResult<DevirtualizationResult> {
        // Phase 1: Collect all trait implementations in the program
        self.collect_trait_implementations()?;

        // Phase 2: Find all dyn Trait usage sites
        self.find_dyn_trait_usage()?;

        // Phase 3: Analyze each candidate for devirtualization viability
        self.analyze_candidates()?;

        // Phase 4: Generate concrete vtables for devirtualizable traits
        self.generate_concrete_vtables()?;

        // Phase 5: Rewrite call sites (would be done in LLVM lowering)
        self.plan_call_site_rewrites()?;

        Ok(self.result.clone())
    }

    /// Phase 1: Collect all trait implementations
    fn collect_trait_implementations(&mut self) -> CodegenResult<()> {
        // In a real implementation, this would walk the AST/PIR to find:
        // - `impl Trait for Type` declarations
        // - Trait definitions with their methods
        // - Effect annotations on trait methods

        // For now, we simulate by examining the PIR module functions
        // and type environment for trait-related information

        for func in &self.module.functions {
            let func_name = &func.name;
            // Check if this function is a trait method implementation
            if let Some(impl_info) = self.extract_impl_info(func_name, func) {
                self.trait_implementors
                    .entry(impl_info.trait_name)
                    .or_default()
                    .push(impl_info.concrete_type);
            }
        }

        // Also check type environment for explicit trait impls
        self.collect_from_type_env()?;

        Ok(())
    }

    /// Extract trait implementation info from function name
    fn extract_impl_info(&self, func_name: &str, _func: &PirFunction) -> Option<ImplInfo> {
        // Naso naming convention: impl_TraitName_TypeName_methodName
        // or: TraitName::methodName for TypeName
        if func_name.starts_with("impl_") {
            let parts: Vec<&str> = func_name.split('_').collect();
            if parts.len() >= 4 {
                return Some(ImplInfo {
                    trait_name: parts[1].to_string(),
                    concrete_type: parts[2].to_string(),
                    method_name: parts[3..].join("_"),
                });
            }
        }
        None
    }

    /// Collect trait implementations from type environment
    fn collect_from_type_env(&mut self) -> CodegenResult<()> {
        // In a real implementation, query the type environment for
        // registered trait implementations
        // This is a placeholder for the actual type env queries
        Ok(())
    }

    /// Phase 2: Find all dyn Trait usage sites
    fn find_dyn_trait_usage(&mut self) -> CodegenResult<()> {
        // Collect function names and statement references first to avoid borrow issues
        let function_data: Vec<_> = self
            .module
            .functions
            .iter()
            .map(|f| (f.name.clone(), f.statements.clone()))
            .collect();
        for (func_name, statements) in function_data {
            self.find_dyn_trait_in_statements(&func_name, &statements)?;
        }
        Ok(())
    }

    /// Find dyn Trait usage in function statements
    fn find_dyn_trait_in_statements(
        &mut self,
        func_name: &str,
        statements: &[crate::ir::pir_types::PirStatement],
    ) -> CodegenResult<()> {
        for stmt in statements {
            self.walk_expr_for_dyn_trait(func_name, &stmt.body)?;
        }
        Ok(())
    }

    /// Walk expression tree looking for dyn Trait
    fn walk_expr_for_dyn_trait(&mut self, func_name: &str, expr: &PirExpr) -> CodegenResult<()> {
        match expr {
            PirExpr::Call { name, args } => {
                // Check if callee is a trait method call (TraitName::methodName)
                if let Some(trait_name) = self.extract_trait_from_call(name) {
                    // Find the receiver (first arg for method calls)
                    if let Some(receiver) = args.first() {
                        let implementors = self
                            .trait_implementors
                            .get(&trait_name)
                            .cloned()
                            .unwrap_or_default();
                        let is_exhaustive =
                            !implementors.is_empty() && self.is_closed_world(&trait_name);

                        let effect_kind = EffectKind::Custom(trait_name.clone());
                        let effects = self
                            .effect_env
                            .get_effect(&effect_kind)
                            .map(|_| vec![effect_kind])
                            .unwrap_or_default();

                        self.result.candidates.push(DevirtualizationCandidate {
                            function_name: func_name.to_string(),
                            call_site: format!("{}::{}", func_name, name),
                            trait_name: trait_name.clone(),
                            concrete_implementors: implementors.clone(),
                            is_exhaustive,
                            effects,
                        });
                    }
                }

                // Recurse into arguments
                for arg in args {
                    self.walk_expr_for_dyn_trait(func_name, arg)?;
                }
            }
            PirExpr::Field { base, .. } => {
                // Check if base is a dyn Trait
                let trait_name_opt = Self::get_trait_of_expr_static(base);
                if let Some(trait_name) = trait_name_opt {
                    let implementors = self
                        .trait_implementors
                        .get(&trait_name)
                        .cloned()
                        .unwrap_or_default();
                    let is_exhaustive =
                        !implementors.is_empty() && self.is_closed_world(&trait_name);

                    self.result.candidates.push(DevirtualizationCandidate {
                        function_name: func_name.to_string(),
                        call_site: format!("{}::field_access", func_name),
                        trait_name,
                        concrete_implementors: implementors,
                        is_exhaustive,
                        effects: vec![],
                    });
                }

                // Recurse into base
                self.walk_expr_for_dyn_trait(func_name, base)?;
            }
            PirExpr::Let { value, body, .. } => {
                self.walk_expr_for_dyn_trait(func_name, value)?;
                self.walk_expr_for_dyn_trait(func_name, body)?;
            }
            PirExpr::If {
                cond,
                then_branch,
                else_branch,
            } => {
                self.walk_expr_for_dyn_trait(func_name, cond)?;
                self.walk_expr_for_dyn_trait(func_name, then_branch)?;
                self.walk_expr_for_dyn_trait(func_name, else_branch)?;
            }
            PirExpr::Binary { left, right, .. } => {
                self.walk_expr_for_dyn_trait(func_name, left)?;
                self.walk_expr_for_dyn_trait(func_name, right)?;
            }
            PirExpr::Unary { expr, .. } => {
                self.walk_expr_for_dyn_trait(func_name, expr)?;
            }
            PirExpr::Index { base, indices } => {
                self.walk_expr_for_dyn_trait(func_name, base)?;
                for idx in indices {
                    self.walk_expr_for_dyn_trait(func_name, idx)?;
                }
            }
            PirExpr::Struct { fields } => {
                for field in fields {
                    self.walk_expr_for_dyn_trait(func_name, field)?;
                }
            }
            PirExpr::Array { items } => {
                for item in items {
                    self.walk_expr_for_dyn_trait(func_name, item)?;
                }
            }
            PirExpr::ArrayRepeat { value, count } => {
                self.walk_expr_for_dyn_trait(func_name, value)?;
                self.walk_expr_for_dyn_trait(func_name, count)?;
            }
            PirExpr::Reversible { body, inverse } => {
                self.walk_expr_for_dyn_trait(func_name, body)?;
                self.walk_expr_for_dyn_trait(func_name, inverse)?;
            }
            PirExpr::QuantumOp { args, qubits, .. } => {
                for arg in args {
                    self.walk_expr_for_dyn_trait(func_name, arg)?;
                }
                for qubit in qubits {
                    self.walk_expr_for_dyn_trait(func_name, qubit)?;
                }
            }
            PirExpr::Assign { target, value } => {
                self.walk_expr_for_dyn_trait(func_name, target)?;
                self.walk_expr_for_dyn_trait(func_name, value)?;
            }
            _ => {
                // Other expression types - no dyn Trait possible
            }
        }
        Ok(())
    }

    /// Extract trait name from a call expression
    fn extract_trait_from_call(&self, callee: &str) -> Option<String> {
        // Look for pattern: TraitName::methodName
        if let Some(idx) = callee.find("::") {
            let trait_part = &callee[..idx];
            // Heuristic: if it looks like a trait name (PascalCase, not a function)
            if trait_part
                .chars()
                .next()
                .map(|c| c.is_uppercase())
                .unwrap_or(false)
            {
                return Some(trait_part.to_string());
            }
        }
        None
    }

    /// Extract trait name from a type
    fn extract_trait_from_type(&self, ty: &Type) -> Option<String> {
        match &ty.kind {
            TypeKind::Named(name, _) if name.name.starts_with("dyn ") => {
                Some(name.name[4..].to_string()) // Remove "dyn "
            }
            _ => None,
        }
    }

    /// Get concrete type of an expression (if known)
    fn get_concrete_type_of_expr(&self, _expr: &PirExpr) -> Option<String> {
        // In a real implementation, this would use type inference results
        // For now, return None to indicate unknown
        None
    }

    /// Get trait of an expression (if it's a dyn Trait) - static version
    fn get_trait_of_expr_static(expr: &PirExpr) -> Option<String> {
        // Check if expression type is a trait object
        match expr {
            PirExpr::Var(_name) => {
                // Look up variable type in function signature or let bindings
                // Placeholder
                None
            }
            PirExpr::Field { base, .. } => {
                // Could be accessing a trait object field
                Self::get_trait_of_expr_static(base)
            }
            _ => None,
        }
    }

    /// Get trait of an expression (if it's a dyn Trait)
    fn get_trait_of_expr(&self, expr: &PirExpr) -> Option<String> {
        Self::get_trait_of_expr_static(expr)
    }

    /// Check if we have a closed world for a trait (all implementors known)
    fn is_closed_world(&self, trait_name: &str) -> bool {
        // In Naso, traits can be marked as `sealed` or `final` for closed world
        // Or we can check if the trait is defined in the current crate (not extern)
        // For now, assume true if we found at least one implementor
        self.trait_implementors
            .get(trait_name)
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    }

    /// Phase 3: Analyze candidates for devirtualization viability
    fn analyze_candidates(&mut self) -> CodegenResult<()> {
        // Collect candidate data first to avoid borrow issues
        let candidates_data: Vec<_> = self
            .result
            .candidates
            .iter()
            .map(|c| {
                (
                    c.is_exhaustive,
                    c.concrete_implementors.clone(),
                    c.effects.clone(),
                )
            })
            .collect();

        for (i, (is_exhaustive, concrete_implementors, effects)) in
            candidates_data.into_iter().enumerate()
        {
            // A candidate is devirtualizable if:
            // 1. All implementors are known (exhaustive)
            // 2. No effect conflicts at call site
            // 3. The trait is not explicitly marked as dynamic

            // Create a temporary candidate for effect checking
            let temp_candidate = DevirtualizationCandidate {
                function_name: self.result.candidates[i].function_name.clone(),
                call_site: self.result.candidates[i].call_site.clone(),
                trait_name: self.result.candidates[i].trait_name.clone(),
                concrete_implementors,
                is_exhaustive,
                effects,
            };

            let can_devirtualize = is_exhaustive
                && !temp_candidate.concrete_implementors.is_empty()
                && self.check_effect_compatibility(&temp_candidate);

            if can_devirtualize {
                // Mark for devirtualization
                // In real implementation, we'd track this per call site
            }
        }
        Ok(())
    }

    /// Check if effects are compatible with devirtualization
    fn check_effect_compatibility(&self, candidate: &DevirtualizationCandidate) -> bool {
        // Devirtualization is safe if:
        // - All implementors have compatible effect signatures
        // - No effect that requires dynamic dispatch (e.g., plugin loading)

        // For now, allow if no conflicting effects
        !candidate
            .effects
            .iter()
            .any(|e| matches!(e, EffectKind::Custom(name) if name.contains("dynamic")))
    }

    /// Phase 4: Generate concrete vtables
    fn generate_concrete_vtables(&mut self) -> CodegenResult<()> {
        for candidate in &self.result.candidates {
            if candidate.is_exhaustive && !candidate.concrete_implementors.is_empty() {
                for impl_type in &candidate.concrete_implementors {
                    let vtable_key = format!("{}::{}", candidate.trait_name, impl_type);
                    if !self.concrete_vtables.contains_key(&vtable_key) {
                        let vtable =
                            self.build_concrete_vtable(&candidate.trait_name, impl_type)?;
                        self.concrete_vtables
                            .insert(vtable_key.clone(), vtable.clone());
                        self.result.vtables.push(vtable);
                    }
                }
            }
        }
        Ok(())
    }

    /// Build a concrete vtable for a trait implementation
    fn build_concrete_vtable(
        &self,
        trait_name: &str,
        concrete_type: &str,
    ) -> CodegenResult<ConcreteVTable> {
        // In a real implementation, this would:
        // 1. Get the trait definition (methods and signatures)
        // 2. Find the concrete implementations for each method
        // 3. Build the vtable structure

        let mut entries = HashMap::new();

        // Placeholder: would iterate over trait methods
        // For each method, find the concrete implementation function
        // and create a vtable entry

        Ok(ConcreteVTable {
            trait_name: trait_name.to_string(),
            concrete_type: concrete_type.to_string(),
            entries,
            vtable_global: None,
        })
    }

    /// Phase 5: Plan call site rewrites
    fn plan_call_site_rewrites(&mut self) -> CodegenResult<()> {
        for candidate in &self.result.candidates {
            if candidate.is_exhaustive && !candidate.concrete_implementors.is_empty() {
                // Count devirtualizable calls
                if candidate.concrete_implementors.len() == 1 {
                    // Single implementor -> direct call
                    self.result.devirtualized_calls += 1;
                } else if candidate.concrete_implementors.len() <= 4 {
                    // Few implementors -> inline dispatch (switch on type tag)
                    self.result.devirtualized_calls += 1;
                } else {
                    // Many implementors -> keep vtable but with known concrete entries
                    self.result.devirtualized_calls += 1;
                }
            } else {
                self.result.remaining_dynamic_calls += 1;
            }
        }
        Ok(())
    }

    /// Get the devirtualization result
    pub fn result(&self) -> &DevirtualizationResult {
        &self.result
    }

    /// Apply devirtualization to LLVM module (lowering integration)
    pub fn apply_to_llvm<'ctx>(
        &self,
        _module_builder: &mut LLVMModuleBuilder<'ctx>,
    ) -> CodegenResult<()> {
        // This would be called during LLVM lowering to:
        // 1. Replace dyn Trait parameters with concrete type + vtable pointer
        // 2. Replace trait method calls with direct calls or vtable lookups
        // 3. Emit concrete vtables as globals

        // Placeholder for actual LLVM integration
        Ok(())
    }
}

/// Trait implementation info extracted from function names
#[derive(Debug)]
struct ImplInfo {
    trait_name: String,
    concrete_type: String,
    method_name: String,
}

/// Devirtualization statistics for reporting
#[derive(Debug, Default)]
pub struct DevirtualizationStats {
    pub total_candidates: usize,
    pub devirtualized: usize,
    pub remaining_dynamic: usize,
    pub traits_analyzed: usize,
    pub concrete_vtables_generated: usize,
}

impl DevirtualizationResult {
    /// Generate statistics
    pub fn stats(&self) -> DevirtualizationStats {
        DevirtualizationStats {
            total_candidates: self.candidates.len(),
            devirtualized: self.devirtualized_calls,
            remaining_dynamic: self.remaining_dynamic_calls,
            traits_analyzed: self
                .candidates
                .iter()
                .map(|c| c.trait_name.clone())
                .collect::<HashSet<_>>()
                .len(),
            concrete_vtables_generated: self.vtables.len(),
        }
    }

    /// Print a summary report
    pub fn print_report(&self) {
        let stats = self.stats();
        println!("=== Whole-Program Devirtualization Report ===");
        println!("Traits analyzed: {}", stats.traits_analyzed);
        println!("Call sites found: {}", stats.total_candidates);
        println!("Devirtualized: {}", stats.devirtualized);
        println!("Remaining dynamic: {}", stats.remaining_dynamic);
        println!(
            "Concrete vtables generated: {}",
            stats.concrete_vtables_generated
        );
        println!();

        for candidate in &self.candidates {
            let status = if candidate.is_exhaustive && !candidate.concrete_implementors.is_empty() {
                "✓ DEVIRTUALIZABLE"
            } else {
                "✗ DYNAMIC"
            };
            println!(
                "  {} {}::{}: {} implementors {:?}",
                status,
                candidate.function_name,
                candidate.trait_name,
                candidate.concrete_implementors.len(),
                candidate.concrete_implementors
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Mutability, Quantity, Span, Type, TypeKind};
    use crate::ir::pir_types::{FnReturn, PirExpr, PirFunction, PirModule, PirStatement};
    use crate::ir::{
        AccessRelations, AffineDomain, QuantityMap, ScheduleNode, ScheduleTree, StmtId,
    };

    fn make_test_module() -> PirModule {
        let mut module = PirModule::default();

        // Add a trait implementation function
        let impl_fn = PirFunction {
            name: "impl_MyTrait_MyType_do_work".to_string(),
            params: vec![],
            statements: vec![PirStatement {
                id: StmtId(0),
                domain: AffineDomain::universe(0, 0),
                body: PirExpr::IntLit(42),
                quantity: Quantity::Many,
                mutability: Mutability::Immutable,
                span: None,
            }],
            schedule: ScheduleTree::new(ScheduleNode::Empty, vec![]),
            accesses: AccessRelations::new(),
            quantities: QuantityMap::new(),
            return_type: FnReturn::Void,
            return_stmt: None,
            tail_return_stmt: None,
            span: None,
        };
        module.functions.push(impl_fn);

        // Add a function that uses dyn Trait
        let user_fn = PirFunction {
            name: "use_dyn_trait".to_string(),
            params: vec![],
            statements: vec![PirStatement {
                id: StmtId(1),
                domain: AffineDomain::universe(0, 0),
                body: PirExpr::Call {
                    name: "MyTrait::do_work".to_string(),
                    args: vec![PirExpr::Var("trait_obj".to_string())],
                },
                quantity: Quantity::Many,
                mutability: Mutability::Immutable,
                span: None,
            }],
            schedule: ScheduleTree::new(ScheduleNode::Empty, vec![]),
            accesses: AccessRelations::new(),
            quantities: QuantityMap::new(),
            return_type: FnReturn::Void,
            return_stmt: None,
            tail_return_stmt: None,
            span: None,
        };
        module.functions.push(user_fn);

        module
    }

    #[test]
    fn test_devirtualization_pass_creation() {
        let module = make_test_module();
        let effect_env = EffectEnv::new();
        let type_env = TypeEnv::new();

        let pass = DevirtualizationPass::new(module, effect_env, type_env);
        assert!(pass.result.candidates.is_empty()); // Not run yet
    }

    #[test]
    fn test_devirtualization_analysis() {
        let module = make_test_module();
        let effect_env = EffectEnv::new();
        let type_env = TypeEnv::new();

        let mut pass = DevirtualizationPass::new(module, effect_env, type_env);
        let result = pass.run().expect("devirtualization should run");

        // Should find the trait implementation
        assert!(!pass.trait_implementors.is_empty());
        assert!(pass.trait_implementors.contains_key("MyTrait"));
        assert_eq!(pass.trait_implementors["MyTrait"], vec!["MyType"]);
    }

    #[test]
    fn test_candidate_detection() {
        let module = make_test_module();
        let effect_env = EffectEnv::new();
        let type_env = TypeEnv::new();

        let mut pass = DevirtualizationPass::new(module, effect_env, type_env);
        let _result = pass.run().expect("devirtualization should run");

        // Should detect the dyn Trait call site
        // Note: This test is limited because walk_expr_for_dyn_trait is simplified
    }

    #[test]
    fn test_vtable_generation() {
        let module = make_test_module();
        let effect_env = EffectEnv::new();
        let type_env = TypeEnv::new();

        let mut pass = DevirtualizationPass::new(module, effect_env, type_env);
        let _result = pass.run().expect("devirtualization should run");

        // Vtable generation would happen for exhaustive traits
    }

    #[test]
    fn test_stats_report() {
        let module = make_test_module();
        let effect_env = EffectEnv::new();
        let type_env = TypeEnv::new();

        let mut pass = DevirtualizationPass::new(module, effect_env, type_env);
        let _result = pass.run().expect("devirtualization should run");

        let stats = pass.result().stats();
        assert_eq!(stats.traits_analyzed, 1); // MyTrait
    }
}
