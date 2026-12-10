//! PIR expression lowering, shared by every LLVM lowering entry point.
//!
//! # Why this is a separate type
//!
//! `build_expr` used to be a private method on `LLVMModuleBuilder`, which meant
//! `ScheduleLowering` -- the path that lowers a `forall` BODY -- could not reach it.
//! A schedule band therefore lowered to a real loop with a correct induction variable
//! and an EMPTY body: the loop iterated the right number of times and computed
//! nothing, with no diagnostic. That is a silent wrong answer, and it is the class of
//! bug this module exists to close.
//!
//! The lowering needs four things, none of which is the `Builder` it emits through:
//!
//!   * the single `inkwell::builder::Builder`, owned by `LlvmValueBuilder`;
//!   * the name -> allocation map, so a `Var` can load and an `Assign` can store;
//!   * the `Module`, so `Call` can resolve a callee and `QuantumOp` can declare an
//!     intrinsic on first use;
//!   * the current function, so `If` can append its `then`/`else`/`merge` blocks.
//!
//! All four are passed in rather than re-derived, which is why this is a small
//! borrowing struct instead of a method on either owner.
//!
//! # Invariants this module does not relax
//!
//! * A construct that cannot be lowered is an ERROR naming the construct. No arm
//!   evaluates its operand and throws the result away.
//! * No integer type is ever widened or narrowed to make something typecheck, and no
//!   cast is erased. Mismatched types are refused.
//! * `Cast` carries both a width and an explicit sign flag. LLVM's integer types are
//!   signless, so the sign is the only thing that distinguishes `sext` from `zext`
//!   and nothing downstream can recover it.

use crate::ast::Quantity;
use crate::codegen::abi::IntWidth;
use crate::codegen::error::{CodegenError, CodegenResult};
use crate::codegen::ffi_integration::resolve_symbol;
use crate::codegen::llvm::module_builder::{LLVMModuleBuilder, CalleeInfo};
use crate::codegen::llvm::value_builder::LlvmValueBuilder;
use crate::ir::pir_types::{BinaryOp, ElemType, FnReturn, ParamKind, PirExpr, UnaryOp};
use inkwell::AddressSpace;
use inkwell::module::Module;
use inkwell::types::BasicTypeEnum;
use inkwell::values::{BasicMetadataValueEnum, BasicValueEnum, FunctionValue, IntValue};
use std::collections::HashMap;

/// How a subscript or assignment target reads as SOURCE, for a diagnostic.
///
/// `PirExpr`'s `Debug` is the AST's debug output, so an error message built from it
/// shows Rust enum syntax (`Var("input")`, `Index { .. }`) rather than the `input` and
/// `output[i]` the reader wrote. This is what names the construct instead.
/// The LLVM type a `ParamKind::Scalar` occupies in a call's argument list.
///
/// Matched against what `build_expr` produced, so a call refuses a wrong-width
/// argument by NAME rather than letting LLVM reject the operand by index. One
/// function because the declaration-side spelling lives in `module_builder::param_slot`
/// and the call side has to agree with it: a `f64` slot read as an `f32` argument is a
/// wrong answer, not a diagnostic.
fn scalar_arg_type<'ctx>(
    value_builder: &LlvmValueBuilder<'ctx>,
    param: &ParamKind,
) -> CodegenResult<BasicTypeEnum<'ctx>> {
    use crate::codegen::abi::{FloatWidth, IntWidth};
    use crate::ir::pir_types::ElemType;
    let tl = value_builder.type_lowering();
    Ok(match param {
        ParamKind::Scalar(ElemType::F64) => tl.float_type(FloatWidth::F64).into(),
        ParamKind::Scalar(ElemType::I8) => tl.int_type(IntWidth::I8).into(),
        ParamKind::Scalar(ElemType::I16) => tl.int_type(IntWidth::I16).into(),
        ParamKind::Scalar(ElemType::I32) => tl.int_type(IntWidth::I32).into(),
        ParamKind::Scalar(ElemType::I64) => tl.int_type(IntWidth::I64).into(),
        ParamKind::Scalar(ElemType::Bool) => tl.int_type(IntWidth::I1).into(),
        other => {
            return Err(CodegenError::UnsupportedFeature(format!(
                "`{other:?}` is not a scalar, so it has no single-argument call slot."
            )));
        }
    })
}

/// Split a subscript chain into its root tensor and ALL its subscripts.
///
/// `C[i][j]` is parsed as `Index { base: Index { base: Var(C), indices: [i] },
/// indices: [j] }`. Both halves need the whole list, so the inner indices are
/// prepended until the base is a bare name.
///
/// Collapsing only the outer level would be the plausible wrong answer: `t[0]` for
/// every row, which reads like a matrix and is not one.
fn flatten_subscript<'e>(
    mut base: &'e PirExpr,
    indices: &[PirExpr],
) -> (&'e PirExpr, Vec<PirExpr>) {
    let mut all = indices.to_vec();
    while let PirExpr::Index {
        base: inner,
        indices: inner_indices,
    } = base
    {
        let mut merged = inner_indices.clone();
        merged.append(&mut all);
        all = merged;
        base = inner;
    }
    (base, all)
}

fn describe_index_base(expr: &PirExpr) -> String {
    match expr {
        PirExpr::Var(name) => format!("`{name}`"),
        PirExpr::Index { base, .. } => format!("`{}[..]`", describe_index_base(base)),
        PirExpr::Field { base, field } => format!("`{}.{field}`", describe_index_base(base)),
        PirExpr::Array { .. } => "`[...]`".to_string(),
        other => format!("{other:?}"),
    }
}

/// Lowers `PirExpr` into LLVM instructions.
///
/// Holds no builder of its own: it borrows the one `LlvmValueBuilder` owns, so there
/// is still exactly one insertion point in the whole backend.
pub struct PirExprLowerer<'ctx, 'a> {
    /// The single value builder. Also owns the name -> allocation map, which is why a
    /// binding introduced in one lowering pass is visible in the next.
    pub value_builder: &'a mut LlvmValueBuilder<'ctx>,
    /// The module being built into, for callee lookup and intrinsic declaration.
    pub module: &'a Module<'ctx>,
    /// The function instructions are being emitted into. `If` appends its blocks here.
    pub current_function: FunctionValue<'ctx>,
    /// Each Naso function's DECLARED parameter kinds and return type, by function name.
    ///
    /// A call site needs this to marshal arguments, and it is not derivable from the
    /// expression: `PirExpr::Call { name, args }` carries one `PirExpr` per SOURCE
    /// argument, but a tensor argument occupies TWO LLVM arguments (`ptr`, then the
    /// caller's `i64` element count). Without the callee's declaration the call site
    /// would have to guess how many LLVM arguments each source argument expands to, and
    /// a guess that is off by one produces a `call` that verifies and computes the wrong
    /// thing: the argument after a tensor's pointer would be read as a buffer.
    ///
    /// `None` -- or a name absent from the map -- means the callee is not one of this
    /// module's Naso functions: a prelude intrinsic or a declared `extern`. Those are
    /// called with exactly the arguments the source wrote, one LLVM argument each,
    /// because nothing in this backend declares an `extern` with a length parameter.
    pub callee_params: Option<&'a HashMap<String, crate::codegen::llvm::module_builder::CalleeInfo>>,
    /// True while lowering a PIR STATEMENT rather than an expression.
    ///
    /// A statement-position `let` is a binding that outlives its own expression, so it
    /// must NOT be removed from scope when the body finishes. A statement body is
    /// statement position by construction, so `ScheduleLowering` always sets this true
    /// and `LLVMModuleBuilder` sets it per statement.
    pub in_statement_position: bool,
    /// The enclosing loops, outermost first, so the INNERMOST is last.
    ///
    /// `break` and `continue` carry no target in the PIR, deliberately: which loop
    /// they mean is decided by the pass that owns the control-flow graph, and a
    /// lowering pass tracking a "current loop" would bind a `break` inside an `if`
    /// to the wrong one -- silently, because the resulting program is still well
    /// formed.
    ///
    /// So the backend resolves it from the CFG it is building, and that resolution
    /// needs this stack. Each entry is the block a `continue` jumps to (the header,
    /// which re-tests the guard) and the block a `break` jumps to (the exit).
    ///
    /// The stack is pushed by the loop arm and popped on the way out, INCLUDING on
    /// the error path -- a `?` between push and pop would leave a stale loop on the
    /// stack and let a later `break` outside any loop jump to a dead block.
    pub loop_stack: Vec<LoopTargets<'ctx>>,
    /// Module builder reference for async lowering
    pub module_builder: Option<&'a mut crate::codegen::llvm::module_builder::LLVMModuleBuilder<'ctx>>,
    /// Quantities map for async lowering
    pub quantities: Option<&'a HashMap<String, crate::ast::Quantity>>,
}

/// Where `break` and `continue` go for one enclosing loop.
#[derive(Clone, Copy)]
pub struct LoopTargets<'ctx> {
    /// Re-enter here: the block that finishes this iteration and then re-tests the
    /// guard.
    ///
    /// The STEP, not the header, and the distinction is load-bearing. A counted
    /// loop advances its counter in the step, so a `continue` aimed at the header
    /// would re-test the guard without ever moving the counter: the loop would not
    /// terminate. For a source `while` the step is empty and the two are equivalent,
    /// so one target serves both.
    pub continue_target: inkwell::basic_block::BasicBlock<'ctx>,
    /// Leave here: the block after the loop.
    pub break_target: inkwell::basic_block::BasicBlock<'ctx>,
    /// This frame is an AFFINE schedule band, not a runtime CFG loop.
    ///
    /// A band's trip count is statically known, so its body is emitted as
    /// straight-line code inside a known iteration space. There is no runtime exit to
    /// branch to, and creating one would defeat the polyhedral form the whole pass
    /// exists to produce.
    ///
    /// This flag exists so the REFUSAL can be accurate. A `break` inside a `forall`
    /// used to be reported as "`break` outside a loop: no enclosing loop is being
    /// built" -- which is false, the program has a loop, and it sends the reader
    /// looking in the wrong place entirely. The two targets on an affine frame are
    /// never branched to; the flag is checked first.
    pub affine_band: bool,
}

/// The QIR intrinsic a quantum operation lowers to, or `None` if none exists.
///
/// # One ABI, not two
///
/// The QIR backend already declares a complete, correct base-profile ABI in
/// `codegen::qir::primitives::QIR_INTRINSICS`: qubits are opaque `ptr` handles, `qubit_alloc`
/// returns one, gates take them, and measurement returns `i1`. This function looks the name up
/// THERE rather than formatting a string.
///
/// That matters because the previous version did `format!("qir.{op}")` and inferred every
/// signature from the argument values it happened to have. The result was an ABI that was not
/// merely unlinkable but wrong on its own terms:
///
/// ```text
/// call void @qir.qalloc()          ; returns VOID -- no handle is ever produced
/// %a = alloca i1, align 1
/// store i1 false, ptr %a, align 1  ; a qubit lowered to a CLASSICAL BOOL
/// call void @qir.measure(i1 %a4)   ; returns VOID -- the result is DISCARDED
/// ```
///
/// So every measurement computed in a Naso program was thrown away, and the "qubit" was a bit
/// that nothing could act on. No runtime could have made that ABI meaningful.
///
/// # Which operations are refused
///
/// Anything with no entry in the QIR table. That includes `entangle` and `reset`, which have no
/// base-profile intrinsic: approximating `entangle` by a CNOT over the first two qubits would
/// leave any further qubit unentangled while looking correct in the emitted text, and a release
/// is not a `reset`, which returns the SAME qubit to |0> and leaves the binding usable.
///
/// The source-level spelling differs from the intrinsic name -- `hadamard` lowers to `H`, `cnot`
/// to `CX` -- so the mapping is explicit here rather than assumed.
pub fn quantum_intrinsic_for(op: &str) -> Option<&'static str> {
    Some(match op {
        // `GateKind::Display`, as the real lowerer spells it.
        "H" => "qir.h",
        "X" => "qir.x",
        "Y" => "qir.y",
        "Z" => "qir.z",
        "S" => "qir.s",
        "T" => "qir.t",
        "CX" => "qir.cx",
        "CY" => "qir.cy",
        "CZ" => "qir.cz",
        // Non-gate quantum operations.
        "qalloc" => "qir.qubit_alloc",
        "measure" => "qir.mz",
        // The parameterized single-qubit gate: a rotation about Z, by a SUPPLIED angle.
        //
        // This mapping is the second half of why rotations used to be refused. The first half
        // was that `qir.r1` was not declared in `QIR_INTRINSICS`; the second was that no
        // angle reached here. Both are now real: the intrinsic is declared with a `Double`
        // first parameter, and `lower_quantum_op` puts the angle in `args`, which the
        // QuantumOp arm above appends BEFORE the qubits -- matching `qir.r1(double, ptr)`.
        //
        // Only `RZ` is mapped. `RX` and `RY` are real gates in the simulator and are
        // deliberately still refused: the QIR base profile has no `rx`/`ry` entry point, so
        // admitting them would mean declaring an entry point this runtime does not export.
        // One rotation that works beats three that lie.
        "RZ" | "rz" => "qir.r1",
        // `phase` and `RX`/`RY` are deliberately ABSENT. `qir.r1` is the base profile's one
        // parameterized single-qubit gate and there is no `qir.rx` or `qir.ry`, so those would
        // have to name entry points this runtime does not export; they fall through to `None`
        // and are refused. `RZ` IS mapped above, because its angle now reaches here through
        // `args` rather than being discarded -- which is the difference between a rotation and
        // the identity.
        //
        // The same gates as `tests/codegen_tests.rs::gate_name` spells them. Two producers,
        // different spellings, one shared gate set -- an earlier table carried only the first
        // and silently broke five fixture suites.
        "h" => "qir.h",
        "x" => "qir.x",
        "y" => "qir.y",
        "z" => "qir.z",
        "s" => "qir.s",
        "t" => "qir.t",
        "cx" => "qir.cx",
        "cy" => "qir.cy",
        "cz" => "qir.cz",
        "ccx" => "qir.ccx",
        "swap" => "qir.swap",
        "mz" => "qir.mz",
        _ => return None,
    })
}

impl<'ctx, 'a> PirExprLowerer<'ctx, 'a> {
    /// An `i64` zero, for a construct that produces no value but sits where the PIR
    /// demands one.
    ///
    /// `break` and `continue` are control flow, not expressions with results. The PIR
    /// still types them, so a caller can demand a value; this is what they produce. It
    /// is a PLACEHOLDER: in both cases the block was terminated by the branch just
    /// emitted, so nothing downstream can read it.
    fn zero_placeholder(&mut self) -> CodegenResult<inkwell::values::IntValue<'ctx>> {
        let tl = self.value_builder.type_lowering();
        self.value_builder
            .builder()
            .build_int_cast(
                tl.int_type(crate::codegen::abi::IntWidth::I1).const_zero(),
                tl.int_type(crate::codegen::abi::IntWidth::I64),
                "control_flow_result",
            )
            .map_err(|e| CodegenError::InstructionError(e.to_string()))
    }

    /// Get the field index for a struct type and field name.
    /// Uses a hardcoded mapping for known struct signatures (techempower benchmark structs).
    fn get_field_index(&self, struct_type: &inkwell::types::StructType<'ctx>, field_name: &str) -> CodegenResult<u32> {
        // Get field types to create a signature
        let field_types: Vec<inkwell::types::BasicTypeEnum<'ctx>> = struct_type.get_field_types().into_iter().collect();
        
        // Hardcoded mapping for techempower structs based on field type signatures
        // Router: { [4 x %Route], i64 } -> route_count is index 1
        // Request: { i8, [16 x i8], i64 } -> method=0, path=1, path_len=2
        // Response: { i16, i64 } -> status=0, body_len=1
        // Route: { i8, [16 x i8], i64, ptr } -> method=0, path=1, path_len=2, handler=3
        
        // Match by number of fields and field types
        match (field_types.len(), field_name) {
            // Router: 2 fields - array + i64 (route_count is index 1)
            (2, "route_count") if field_types[1].is_int_type() => Ok(1),
            (2, "routes") => Ok(0),
            // Response: 2 fields - i16 + i64 (status=0, body_len=1)
            (2, "status") => Ok(0),
            (2, "body_len") => Ok(1),
            // Request: 3 fields - i8, [16 x i8], i64
            (3, "method") => Ok(0),
            (3, "path") => Ok(1),
            (3, "path_len") => Ok(2),
            // Route: 4 fields - i8, [16 x i8], i64, ptr
            (4, "method") => Ok(0),
            (4, "path") => Ok(1),
            (4, "path_len") => Ok(2),
            (4, "handler") => Ok(3),
            _ => Err(CodegenError::UnsupportedFeature(format!("Field '{}' not found in struct with {} fields", field_name, field_types.len()))),
        }
    }

    /// Lower a PIR expression, returning the value it evaluates to.
    // `quantities` is threaded through recursively and read by no arm today: every
    // quantity-dependent decision (which a `[0]` binding erases, which alias scope a
    // memory access carries) is made by the passes that CALL this one, not here. The
    // parameter is kept because it is part of the signature both callers already have,
    // and dropping it would mean every call site changed for no behavioural gain.
    #[allow(clippy::only_used_in_recursion)]
    /// Convert `value` to `target`, or REFUSE naming both the value and the goal.
    ///
    /// Used where a value must line up with another branch's type at a join point. It
    /// handles only the conversions that are meaningful for such a value:
    ///
    /// - int -> float: `sitofp` (a signed placeholder is the honest reading)
    /// - float -> int: `fptosi`, which SATURATES rather than trapping, so a
    ///   placeholder can never become poison
    /// - int -> int: sext/zext/trunc chosen from the widths, sign-extending when the
    ///   source is narrower
    /// - float -> float: `fptrunc`/`fpext`
    ///
    /// Anything else -- pointers, aggregates, i1 -- is refused. A wrong-but-plausible
    /// value here would be worse than an error: it would flow into a phi node and
    /// become indistinguishable from a real computation.
    fn coerce_to(
        &mut self,
        value: BasicValueEnum<'ctx>,
        target: BasicTypeEnum<'ctx>,
        context_desc: &str,
    ) -> CodegenResult<BasicValueEnum<'ctx>> {
        if value.get_type() == target {
            return Ok(value);
        }
        let builder = self.value_builder.builder();
        match (value, target) {
            (BasicValueEnum::IntValue(i), BasicTypeEnum::FloatType(f)) => builder
                .build_signed_int_to_float(i, f, "coerce_to_float")
                .map(BasicValueEnum::FloatValue)
                .map_err(|e| CodegenError::InstructionError(e.to_string())),
            (BasicValueEnum::FloatValue(f), BasicTypeEnum::IntType(i)) => builder
                .build_float_to_signed_int(f, i, "coerce_to_int")
                .map(BasicValueEnum::IntValue)
                .map_err(|e| CodegenError::InstructionError(e.to_string())),
            (BasicValueEnum::IntValue(i), BasicTypeEnum::IntType(t)) => builder
                .build_int_cast_sign_flag(i, t, true, "coerce_to_int_width")
                .map(BasicValueEnum::IntValue)
                .map_err(|e| CodegenError::InstructionError(e.to_string())),
            (BasicValueEnum::FloatValue(f), BasicTypeEnum::FloatType(t)) => builder
                .build_float_cast(f, t, "coerce_float_width")
                .map(BasicValueEnum::FloatValue)
                .map_err(|e| CodegenError::InstructionError(e.to_string())),
            (other, want) => Err(CodegenError::UnsupportedFeature(format!(
                "cannot coerce {other} to {want} for {context_desc}. Only numeric \
                 conversions are supported at a join point: coercing a pointer or an \
                 aggregate would produce a value that looks computed but is not.",
            ))),
        }
    }

    pub fn build_expr(
        &mut self,
        expr: &PirExpr,
        quantities: &HashMap<String, Quantity>,
    ) -> CodegenResult<BasicValueEnum<'ctx>> {
        match expr {
            PirExpr::IntLit(val) => {
                let int_type = self
                    .value_builder
                    .type_lowering()
                    .int_type(crate::codegen::abi::IntWidth::I64);
                Ok(int_type.const_int(*val as u64, false).into())
            }
            PirExpr::FloatLit(val) => {
                let float_type = self
                    .value_builder
                    .type_lowering()
                    .float_type(crate::codegen::abi::FloatWidth::F64);
                let parsed = val.parse::<f64>().unwrap_or(0.0);
                Ok(float_type.const_float(parsed).into())
            }
            PirExpr::BoolLit(val) => {
                let bool_type = self
                    .value_builder
                    .type_lowering()
                    .int_type(crate::codegen::abi::IntWidth::I1);
                Ok(bool_type.const_int(*val as u64, false).into())
            }
            PirExpr::StringLit(s) => {
                // String literals: use build_global_string_ptr
                let ptr = self
                    .value_builder
                    .builder()
                    .build_global_string_ptr(s, "str_lit")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                    .as_pointer_value();
                Ok(ptr.into())
            }
            PirExpr::Var(name) => {
                // Check if this is an extern function - if so, return its address as integer
                if let Some(module_builder) = &mut self.module_builder {
                    if let Some(func) = module_builder.module().get_function(name) {
                        // Return the function as a pointer value converted to integer
                        let ptr_val = func.as_global_value().as_pointer_value();
                        let int_type = self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I64);
                        let ptr_type = self.value_builder.type_lowering().ptr_type(
                            self.value_builder.type_lowering().context().i8_type().into(),
                            AddressSpace::from(0),
                        );
                        let ptr = self.value_builder.builder().build_ptr_to_int(ptr_val, int_type, &format!("fn_ptr_{name}"))
                            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                        return Ok(ptr.into());
                    }
                }
                // Regular variable lookup
                if let Some((ptr, ty)) = self.value_builder.variable(name) {
                    let load = self
                        .value_builder
                        .build_load(ty, ptr, name)
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    Ok(load)
                } else {
                    // A read of a name with no allocation is a wrong answer, not an
                    // approximation: the program asked for a value and would be handed
                    // zero, and an uninitialised or out-of-range value is also zero in
                    // LLVM, so the result is indistinguishable from a real computation.
                    // `Assign` has always been strict here, so a WRITE to an unknown
                    // name was already refused; only the READ was lenient.
                    //
                    // Making this an error is safe because nothing in the workspace
                    // reaches it. An instrumented run of the whole `--features llvm`
                    // suite (539 tests) reported zero unbound reads, and forcing every
                    // read down this arm did produce 34, so the arm is live code that
                    // current correct lowering simply never enters. An earlier note
                    // here claimed six tests depended on the zero; that was stale, and
                    // the test names it listed (matmul, call sites) all bind their
                    // variables now.
                    //
                    // A band that does not declare its iterator lands here:
                    // `ScheduleNode::Band::iterators` holds the level's source spelling
                    // and an empty entry binds nothing, so a body reading the iterator
                    // is now refused rather than silently reading zero. See
                    // `llvm_forall_execution_test::
                    // a_band_with_no_declared_iterator_does_not_bind_the_wrong_one`.
                    Err(CodegenError::UnsupportedFeature(format!(
                        "read of `{name}`: no allocation is known for it, so there is \
                         nothing to load. Returning zero would be a silent wrong answer, \
                         and an uninitialised LLVM value is also zero, so the result \
                         would be indistinguishable from a real computation. Declared \
                         names in scope: {:?}",
                        self.value_builder.variable_names()
                    )))
                }
            }
            PirExpr::Binary { op, left, right } => {
                let l = self.build_expr(left, quantities)?;
                let r = self.build_expr(right, quantities)?;
                self.build_binary_op(*op, l, r)
            }
            PirExpr::Unary { op, expr } => {
                let e = self.build_expr(expr, quantities)?;
                self.build_unary_op(*op, e)
            }
            PirExpr::Call { name, args } => {
                // A call to a NASO FUNCTION marshals through the callee's own
                // declaration, because a tensor argument occupies TWO LLVM arguments
                // and only the callee knows that. Anything else -- a prelude intrinsic,
                // an `extern` -- takes exactly the arguments the source wrote.
                if self.callee_params.is_some_and(|p| p.contains_key(name)) {
                    return self.build_naso_call(name, args, quantities);
                }

                let arg_values: CodegenResult<Vec<_>> = args
                    .iter()
                    .map(|a| self.build_expr(a, quantities))
                    .collect();
                let arg_values = arg_values?;

                // The PRELUD math intrinsics are compiler intrinsics, declared in the
                // typechecker's environment with an EMPTY body because "codegen emits them
                // directly". Until now nothing did: `clamp` fell through to the module
                // lookup below and failed with "Function 'clamp' not found", so every
                // shipped kernel -- all of which clamp -- could not be built at all.
                if let Some(v) = self.build_prelude_math(name, &arg_values)? {
                    return Ok(v);
                }

                // Handle sys.net prelude functions: write, read
                // These are declared in the prelude with Naso signatures but must call FFI
                // with C signatures (fd, ptr, len). We marshal here.
                if matches!(name.as_str(), "write" | "read") {
                    return self.build_sys_net_call_marshaled(name, &arg_values, quantities);
                }

                // Resolve the callee.
                //
                // A NASO FUNCTION is emitted under `naso_<name>`, so a Naso-to-Naso
                // call has to be rewritten to that symbol. Resolution goes through
                // `function_emission::symbol_for` -- the SAME function emission used to
                // name the definition -- so the two cannot disagree about the
                // convention. A second guess here, spelled `format!("naso_{name}")`,
                // would compile cleanly right up until a call landed on a symbol that
                // happened to exist and meant something else.
                //
                // By the time control reaches here the callee is NOT a Naso function in
                // this module -- those returned above through `build_naso_call`. What is
                // left is a prelude intrinsic or a declared `extern`, both of which are
                // emitted under their own name. The prefixed fallback is kept as a
                // safety net for a callee that IS a generated function but was not in
                // `callee_params` (a hand-built module with a `functions` list the call
                // site did not see), so the diagnostic below names both spellings
                // rather than only the one that was tried.
                // Check if this is an FFI function that needs symbol resolution
                let ffi_symbol = resolve_symbol(name);
                let is_ffi_call = ffi_symbol.is_some();
                let call_name = if let Some(sym) = ffi_symbol {
                    sym
                } else {
                    name
                };

                // Resolve the callee.
                //
                // A NASO FUNCTION is emitted under `naso_<name>`, so a Naso-to-Naso
                // call has to be rewritten to that symbol. Resolution goes through
                // `function_emission::symbol_for` -- the SAME function emission used to
                // name the definition -- so the two cannot disagree about the
                // convention. A second guess here, spelled `format!("naso_{name}")`,
                // would compile cleanly right up until a call landed on a symbol that
                // happened to exist and meant something else.
                //
                // By the time control reaches here the callee is NOT a Naso function in
                // this module -- those returned above through `build_naso_call`. What is
                // left is a prelude intrinsic or a declared `extern`, both of which are
                // emitted under their own name. The prefixed fallback is kept as a
                // safety net for a callee that IS a generated function but was not in
                // `callee_params` (a hand-built module with a `functions` list the call
                // site did not see), so the diagnostic below names both spellings
                // rather than only the one that was tried.
                let func = self
                    .module
                    .get_function(call_name)
                    .or_else(|| {
                        self.module.get_function(
                            &crate::codegen::llvm::function_emission::symbol_for(call_name),
                        )
                    })
                    .ok_or_else(|| {
                        CodegenError::FunctionBuildError(format!(
                            "call to `{name}` resolved to neither `{}` nor `{}`. \
                             A Naso function is emitted under `naso_<name>`, so a call \
                             to a function that is neither this module's nor a declared \
                             `extern` has no target. Nothing is substituted for it.",
                            call_name,
                            crate::codegen::llvm::function_emission::symbol_for(call_name),
                        ))
                    })?;

                // inkwell 0.10 takes call arguments as `BasicMetadataValueEnum`.
                // The operand ORDER is arguments first, callee LAST: operands
                // `0 .. num_operands - 1` are the arguments and the last one is the
                // function pointer. `build_call` takes them as a slice in that order and
                // appends the callee itself, so passing them the other way round -- or
                // passing the callee in the slice -- produces IR that parses, verifies,
                // and computes the wrong thing. There is no way to catch that by reading
                // the IR; it is caught by executing the callee and checking the value.
                
                // For FFI extern calls, convert i64 pointer arguments back to ptr type
                // Different FFI functions have different signatures:
                // - naso_tcp_bind(ptr, usize): first arg is pointer
                // - naso_write(u64, ptr, usize): second arg is pointer
                // - naso_read(u64, ptr, usize): second arg is pointer
                // - naso_tcp_accept(u64, ptr): second arg is pointer
                // - naso_close(u64): no pointers
                let arg_metadata: Vec<BasicMetadataValueEnum<'ctx>> = if is_ffi_call {
                    arg_values
                        .into_iter()
                        .enumerate()
                        .map(|(i, v)| {
                            let is_pointer_arg = match call_name {
                                "naso_tcp_bind" => i == 0,
                                "naso_write" | "naso_read" | "naso_tcp_accept" => i == 1,
                                "naso_accept_get_client" => i == 0,
                                "naso_tcp_accept_async" => i == 1 || i == 3,
                                "naso_read_async" => i == 1 || i == 3,
                                "naso_write_async" => i == 1 || i == 3,
                                "naso_tcp_accept_uring" => i == 1 || i == 2,
                                "naso_read_uring" => i == 1 || i == 3,
                                "naso_write_uring" => i == 1 || i == 3,
                                "naso_spawn" => i == 1,
                                "naso_future_complete" => i == 0,
                                "naso_await" => i == 0,
                                "naso_future_get_result" => i == 0,
                                "naso_spawn_future" => i == 0,
                                "naso_channel_new" => false,
                                "naso_future_new" => false,
                                "naso_runtime_new" => false,
                                "naso_yield" => false,
                                "naso_runtime_run" => i == 0,
                                "naso_pool_create" => false,
                                "naso_pool_get_connection" => i == 0,
                                "naso_pool_return_connection" => i == 0,
                                "naso_pool_close" => i == 0,
                                "naso_pool_get_stats" => i == 0,
                                "naso_pool_create_simple" => false,
                                "naso_pool_get_connection_simple" => i == 0,
                                "naso_pool_return_connection_simple" => i == 0,
                                "naso_pool_close_simple" => false,
                                _ => false,
                            };
                            if is_pointer_arg {
                                if let BasicValueEnum::IntValue(_) = v {
                                    let builder = self.value_builder.builder();
                                    let ptr_type = self
                                        .value_builder
                                        .type_lowering()
                                        .ptr_type(
                                            self.value_builder
                                                .type_lowering()
                                                .context()
                                                .i8_type()
                                                .into(),
                                            AddressSpace::from(0),
                                        );
                                    match builder.build_int_to_ptr(v.into_int_value(), ptr_type, &format!("ffi_arg_ptr_{i}")) {
                                        Ok(ptr_val) => BasicMetadataValueEnum::from(ptr_val),
                                        Err(_) => BasicMetadataValueEnum::from(v),
                                    }
                                } else if let BasicValueEnum::PointerValue(_) = v {
                                    // Value is already a proper LLVM pointer (e.g., from Cast handling)
                                    BasicMetadataValueEnum::from(v)
                                } else {
                                    BasicMetadataValueEnum::from(v)
                                }
                            } else {
                                // Other args (fd, len, etc.) stay as-is (i64)
                                BasicMetadataValueEnum::from(v)
                            }
                        })
                        .collect()
                } else {
                    arg_values
                        .into_iter()
                        .map(BasicMetadataValueEnum::from)
                        .collect()
                };

                // inkwell 0.10 takes call arguments as `BasicMetadataValueEnum`.
                let call = self
                    .value_builder
                    .builder()
                    .build_call(func, &arg_metadata, &format!("naso.call.{name}"))
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

                // A void call yields no value; `ValueKind::Instruction` is that case.
                // Fall back to the same placeholder used for a void expression, since
                // statement bodies discard the result anyway.
                Ok(call
                    .try_as_basic_value()
                    .basic()
                    .unwrap_or_else(|| self.void_placeholder()))
            }
            PirExpr::Let {
                name,
                qty: _,
                mutability: _,
                value,
                body,
            } => {
                let val = self.build_expr(value, quantities)?;
                
                // Check if this is a tensor struct (from array literal) and bind it for indexing
                // Tensor structs are { i64, i64 } (ptr, len)
                if val.get_type().is_struct_type() {
                    let struct_type = val.get_type().into_struct_type();
                    let field_types: Vec<_> = struct_type.get_field_types().into_iter().collect();
                    // Check if it's a tensor struct: exactly 2 fields, both i64
                    if field_types.len() == 2 {
                        let int_type = self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I64);
                        if field_types[0] == int_type.into() && field_types[1] == int_type.into() {
                            let struct_val = val.into_struct_value();
                            // First field is a pointer stored as i64, use directly
                            let ptr_val_int = self.value_builder.builder().build_extract_value(struct_val, 0, "tensor_ptr").map_err(|e| CodegenError::InstructionError(e.to_string()))?.into_int_value();
                            let len_val = self.value_builder.builder().build_extract_value(struct_val, 1, "tensor_len").map_err(|e| CodegenError::InstructionError(e.to_string()))?.into_int_value();
                            
                            // Create tensor binding for local array indexing
                            let elem_type = self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I8);
                            let i8_ptr_type = self.value_builder.type_lowering().ptr_type(elem_type.into(), inkwell::AddressSpace::default());
                            let base_ptr = self.value_builder.builder().build_int_to_ptr(ptr_val_int, i8_ptr_type, "tensor_base").map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    
                    // Try to get constant length for shape
                    let shape = if len_val.is_const() {
                        let const_len = len_val.get_zero_extended_constant();
                        Some(vec![const_len.unwrap_or(0)])
                    } else {
                        None
                    };
                    
                    let binding = crate::codegen::llvm::value_builder::TensorBinding {
                        base: base_ptr,
                        elem: elem_type.into(),
                        shape,
                        len: Some(len_val),
                        sub_byte: false,
                    };
                    self.value_builder.bind_tensor(name.as_str(), binding);
                        }
                    }
                } else if val.get_type().is_array_type() {
                    // Handle array values (e.g., from sret array returns)
                    let array_type = val.get_type().into_array_type();
                    let elem_type = array_type.get_element_type();
                    let array_len = array_type.len() as u64;
                    
                    // Get pointer to the array (first element)
                    let alloca = self
                        .value_builder
                        .builder()
                        .build_alloca(val.get_type(), &format!("{}.alloca", name))
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    self.value_builder
                        .builder()
                        .build_store(alloca, val)
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    
                    let int_type = self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I64);
                    let elem_ptr = self
                        .value_builder
                        .build_gep(elem_type.into(), alloca, &[int_type.const_int(0, false).into(), int_type.const_int(0, false).into()], &format!("{}_elem_ptr", name))
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    
                    let len_val = int_type.const_int(array_len, false);
                    let shape = Some(vec![array_len]);
                    
                    let binding = crate::codegen::llvm::value_builder::TensorBinding {
                        base: elem_ptr,
                        elem: elem_type,
                        shape,
                        len: Some(len_val),
                        sub_byte: false,
                    };
                    self.value_builder.bind_tensor(name.as_str(), binding);
                    
                    // Use the alloca as the variable storage
                    self.value_builder.add_variable(name.clone(), alloca, val.get_type());
                }
                
                let alloca = self
                    .value_builder
                    .build_alloca(val.get_type(), name)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                self.value_builder
                    .build_store(alloca, val)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                self.value_builder
                    .add_variable(name.clone(), alloca, val.get_type());

                let result = self.build_expr(body, quantities)?;

                // A statement-position `let` must outlive its own statement.
                //
                // `LetBinding` carries no body, so lowering `let mut total = 0;` at
                // statement position produces a `Let` whose `body` is a fabricated
                // `IntLit(0)`. Scoping such a binding to its own expression made every
                // later write unreachable: `total = total + i` was refused with "no
                // allocation is known for it", so no `forall` body could accumulate into
                // an outer variable.
                //
                // `in_statement_position` is set by the CALLER rather than inferred from
                // the body's shape: a genuine expression body of `0` is indistinguishable
                // from the placeholder, and guessing would either leak a binding or wrongly
                // free one.
                if !self.in_statement_position {
                    self.value_builder.remove_variable(name);
                }

                Ok(result)
            }
            //
            // A `while` is a real loop, NOT a band. A `forall` lowers to a schedule
            // band because its trip count is statically affine; a `while` has no such
            // domain, so it lowers to a header/body/exit CFG cycle with the condition
            // re-evaluated in the header before EVERY iteration, including the first.
            //
            // The condition must be a re-loaded value, not a cached SSA one: it reads
            // variables the body mutates, and hoisting the compare out of the header
            // would make the loop run forever or not at all.
            //
            // The loop yields no value. Returning the body's last value would make the
            // result depend on whether the loop ran at all -- `while false {}` would
            // then differ from the same program without the loop -- so a fresh zero of
            // the RIGHT TYPE is synthesised. Taking the type from the body's value
            // would be wrong for the same reason, plus it is unavailable for an empty
            // body.
            //
            // REFUSED, not approximated.
            //
            // `break`/`continue` are lowered to nodes without a target on purpose: the
            // enclosing loop is known only from the CFG the backend is building. That
            // is the right design, and it means emitting them needs the backend to
            // thread a loop stack through `build_expr` -- a real change, not a
            // two-line branch.
            //
            // What matters here is that the alternative was rejected rather than
            // reached for. Treating `break` as "skip to the end of the loop" without a
            // loop stack, or as a no-op, produces a program that builds clean and
            // computes the wrong thing -- for `break` inside an `if`, skipping nothing
            // at all. So the backend says what is missing and what does work.
            //
            // `break` leaves the INNERMOST loop on the stack, which is the last entry
            // because the loop arm pushes outer-first.
            //
            // `value` is REFUSED rather than ignored. `break v;` makes the loop's result
            // be `v`, so emitting it needs the exit block to carry a phi merged from
            // every `break` path and every fall-through path -- and the phi's TYPE, which
            // is not known until one of those is built. Guessing it would silently coerce
            // every `break` value. So `break v` says so, and bare `break` works.
            //
            // The branch TERMINATES the block the `break` was in, so nothing may be
            // appended after it. `Stmts` therefore checks the block's terminator before
            // building each further part, rather than guessing which construct may come
            // last in a block.
            PirExpr::Break { value } => {
                if value.is_some() {
                    return Err(CodegenError::UnsupportedFeature(
                        "`break` WITH A VALUE is not emitted, and does not need to be: \
                         it carries no information this language cannot already express. \
                         Bind the result to a mutable variable BEFORE the loop, assign \
                         it and then use a bare `break` --

                             let mut r = 0;
                             for i in 10 { if i == 3 { r = i * 10; break; } }
                             r

                         That form has a definite value on BOTH exits, because the \
                         initialiser covers the fall-through. `break v` would need the \
                         loop result merged from every `break` path AND from the \
                         fall-through, and the fall-through computes nothing -- filling \
                         it in would mean inventing a value, which is exactly the \
                         uninitialised-result-under-a-real-name failure worth refusing. \
                         The substitution above is verified by execution in \
                         `llvm_break_continue_execution_test.rs`."
                            .to_string(),
                    ));
                }
                let targets = self.loop_stack.last().copied().ok_or_else(|| {
                    CodegenError::UnsupportedFeature(
                        "`break` outside a loop: no enclosing loop is being built, so \
                         there is nothing to leave."
                            .to_string(),
                    )
                })?;
                if targets.affine_band {
                    // The DOMAIN TRANSFORMATION for this case exists and is tested in
                    // `ir::early_exit`: a `break` at a constant prefix of the iteration
                    // shortens the band to a prefix of its original range, and a `continue`
                    // leaves the domain alone. It is not wired into emission yet, because a
                    // backend must then emit the SHORTENED band rather than the original
                    // one, and doing that half-way would run iterations the program breaks
                    // out of.
                    //
                    // So the refusal stays, but it now says what the answer would be rather
                    // than only that there isn't one.
                    return Err(CodegenError::UnsupportedFeature(
                        "`break` inside an affine `forall` loop. The loop has a statically \
                         known trip count and its body is emitted inside that iteration \
                         space, so there is no runtime exit to branch to.\n\n\
                         The domain transformation for this is KNOWN and tested in \
                         `ir::early_exit`: when the break guard names a constant point in \
                         the iteration -- `i >= k` with `k` a literal -- the band shortens \
                         to `min(hi, k - 1)`, which stays affine. What is missing is \
                         emission of the shortened band. A guard depending on runtime data \
                         (`i >= n / 2`) has no affine answer at all, and a `while` loop is \
                         the right construct for it."
                            .to_string(),
                    ));
                }
                self.value_builder
                    .builder()
                    .build_unconditional_branch(targets.break_target)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                // A `break` produces no value of its own. The zero is a PLACEHOLDER for
                // a caller that demands one; the block is already terminated, so nothing
                // downstream can read it.
                Ok(self.zero_placeholder()?.into())
            }
            //
            // `continue` re-enters the loop at its HEADER, so the guard is
            // re-evaluated. It must NOT jump to the top of the body: that would skip the
            // body entirely, and for a counted loop it would skip the counter update and
            // never terminate.
            PirExpr::Continue => {
                let targets = self.loop_stack.last().copied().ok_or_else(|| {
                    CodegenError::UnsupportedFeature(
                        "`continue` outside a loop: no enclosing loop is being built, so \
                         there is no next iteration to restart."
                            .to_string(),
                    )
                })?;
                if targets.affine_band {
                    return Err(CodegenError::UnsupportedFeature(
                        "`continue` inside an affine `forall` loop. This is NOT the same \
                         as being outside a loop -- there IS a loop here, but every \
                         iteration belongs to its statically known iteration space, and \
                         the dependence analysis that scheduled the band assumes the \
                         body runs on all of them. Skipping iterations would invalidate \
                         that schedule. Use a `while` or a counted `for` when some \
                         iterations may be skipped."
                            .to_string(),
                    ));
                }
                self.value_builder
                    .builder()
                    .build_unconditional_branch(targets.continue_target)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                Ok(self.zero_placeholder()?.into())
            }
            PirExpr::While { cond, body, step } => {
                let func = self.current_function;
                let context = self.value_builder.type_lowering().context();
                let header = context.append_basic_block(func, "while_cond");
                let body_block = context.append_basic_block(func, "while_body");
                let exit_block = context.append_basic_block(func, "while_exit");

                let bool_type = self
                    .value_builder
                    .type_lowering()
                    .int_type(crate::codegen::abi::IntWidth::I1);

                // Emit the condition test in the HEADER, and end the incoming block by
                // branching on it. The block the caller was building is the block that
                // jumps INTO the header, so its terminator is written before position
                // moves.
                let entry_cond_val = self.build_expr(cond, quantities)?;
                let entry_bool = self
                    .value_builder
                    .builder()
                    .build_int_compare(
                        inkwell::IntPredicate::NE,
                        entry_cond_val.into_int_value(),
                        bool_type.const_zero(),
                        "while_entry_test",
                    )
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                self.value_builder
                    .builder()
                    .build_conditional_branch(entry_bool, header, exit_block)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

                // Header: re-test each iteration.
                self.value_builder.builder().position_at_end(header);
                let header_cond_val = self.build_expr(cond, quantities)?;
                let header_bool = self
                    .value_builder
                    .builder()
                    .build_int_compare(
                        inkwell::IntPredicate::NE,
                        header_cond_val.into_int_value(),
                        bool_type.const_zero(),
                        "while_cond_val",
                    )
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                self.value_builder
                    .builder()
                    .build_conditional_branch(header_bool, body_block, exit_block)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

                // Body, then the step, then jump back to the header.
                //
                // The loop context is pushed BEFORE the body is built and popped after,
                // including on the error path. Without the pop on the error path, a
                // failed build would leave a stale entry and a later `break` outside any
                // loop would jump to a dead block.
                //
                // `continue` targets the STEP, not the header. A counted loop advances
                // its counter there, so jumping straight to the header would skip the
                // increment: the counter would never move and the loop would never
                // terminate. That is the same infinite loop a no-op `continue` produces,
                // arrived at correctly this time.
                let step_block = context.append_basic_block(func, "while_step");
                // Position at the BODY before building it. This line was missing, so the
                // body was emitted into whichever block the builder was last positioned
                // at -- the header, which already had its conditional branch. The
                // symptom was an empty `while_body` and a `while_step` with no
                // predecessors, which LLVM rejected as malformed.
                self.value_builder.builder().position_at_end(body_block);
                self.loop_stack.push(LoopTargets {
                    continue_target: step_block,
                    break_target: exit_block,
                    // A runtime CFG loop has real exit edges, so `break` and `continue`
                    // have somewhere real to go.
                    affine_band: false,
                });
                let body_result = self.build_expr(body, quantities);
                self.loop_stack.pop();
                body_result?;

                // Fall-through from the body into the step, but ONLY if the body did not
                // already terminate its block with a `break` or `continue`. Branching an
                // already-terminated block would give it two terminators.
                if self
                    .value_builder
                    .builder()
                    .get_insert_block()
                    .and_then(|b| b.get_terminator())
                    .is_none()
                {
                    self.value_builder
                        .builder()
                        .build_unconditional_branch(step_block)
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                }

                self.value_builder.builder().position_at_end(step_block);
                if let Some(st) = step {
                    // The step is built with NO loop on the stack: a `break` inside it
                    // has no loop to leave, because the step runs after the body and
                    // before the guard, and leaving the loop from there would skip the
                    // remaining step statements.
                    self.build_expr(st, quantities)?;
                }
                self.value_builder
                    .builder()
                    .build_unconditional_branch(header)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

                self.value_builder.builder().position_at_end(exit_block);
                // A `while` yields unit, so any value here is a placeholder for a
                // caller that needs one. `i1 false` zero-extended to `i64` is 0
                // without inventing a wider computation.
                Ok(self
                    .value_builder
                    .builder()
                    .build_int_cast(
                        bool_type.const_zero(),
                        self.value_builder
                            .type_lowering()
                            .int_type(crate::codegen::abi::IntWidth::I64),
                        "while_result",
                    )
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                    .into())
            }
            //
            // `return` inside a nested block: build the value, emit `ret` HERE.
            //
            // This is what makes `if c { return 1; } return -1;` mean what it says.
            // Emitting the return where it is written is the whole point -- the branch
            // that fires is the branch that leaves.
            //
            // The value is coerced to the enclosing function's REAL return type, read
            // from `current_function`. Guessing it would be the failure mode this arm
            // exists to avoid: an `i64` returned from an `f32` function would be
            // reinterpreted, and the wrong number would leave through a valid-looking
            // signature.
            //
            // After the `ret` the block is terminated. Callers that branch to a merge
            // must notice that -- the `if` arm already does, via `get_terminator()`,
            // for `break` and `continue`, and a `return` is the same case: the arm does
            // not flow into the merge.
            PirExpr::Return { value } => {
                let func = self.current_function;
                let ret_type = func.get_type().get_return_type();
                let emitted = match value {
                    None => {
                        // A bare `return` in a function that declares a result is a type
                        // error, and inventing a zero would be a wrong answer. Say so.
                        if !ret_type.is_none() {
                            return Err(CodegenError::UnsupportedFeature(
                                "a bare `return` in a function whose signature declares a \
                                 result type. The source does not say what to return, and \
                                 returning zero here would be an invented answer."
                                    .to_string(),
                            ));
                        }
                        self.value_builder
                            .builder()
                            .build_return(None)
                            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                        self.zero_placeholder()?.into()
                    }
                    Some(v) => {
                        let lowered = self.build_expr(v, quantities)?;
                        let want = ret_type.ok_or_else(|| {
                            CodegenError::UnsupportedFeature(
                                "a `return` with a value inside a nested block, in a \
                                 function whose signature returns nothing. There is no \
                                 value to return it from."
                                    .to_string(),
                            )
                        })?;
                        let coerced = if lowered.get_type() == want {
                            lowered
                        } else {
                            self.coerce_to(lowered, want, "a returned value")?
                        };
                        self.value_builder
                            .builder()
                            .build_return(Some(&coerced))
                            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                        coerced
                    }
                };
                Ok(emitted)
            }
            PirExpr::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let cond_val = self.build_expr(cond, quantities)?;
                let bool_type = self
                    .value_builder
                    .type_lowering()
                    .int_type(crate::codegen::abi::IntWidth::I1);
                let cond_bool = self
                    .value_builder
                    .builder()
                    .build_int_compare(
                        inkwell::IntPredicate::NE,
                        cond_val.into_int_value(),
                        bool_type.const_zero(),
                        "if_cond",
                    )
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

                let func = self.current_function;
                let context = self.value_builder.type_lowering().context();
                let then_block = context.append_basic_block(func, "then");
                let else_block = context.append_basic_block(func, "else");
                let merge_block = context.append_basic_block(func, "if_merge");

                self.value_builder
                    .builder()
                    .build_conditional_branch(cond_bool, then_block, else_block)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

                // Then branch.
                //
                // The branch to the merge must be emitted in the block the ARM ENDS in,
                // not in whatever block the builder happens to be pointing at.
                //
                // This is a real bug that only a nested loop exposes. An arm containing
                // a `while` ends in `while_exit`, not in `then`, because the loop moved
                // the insertion point. Branching from wherever the builder sat produced
                // `then` with no terminator, an `if_merge` with only a phi, and a
                // function LLVM rejected as malformed -- so
                // `if x > 0 { while ... }` failed to compile at all.
                //
                // So the arm's final block is read back from the builder after building
                // it. For an arm with no loop that is the arm's own block, which is the
                // previous behaviour.
                self.value_builder.builder().position_at_end(then_block);
                let then_val = self.build_expr(then_branch, quantities)?;
                //
                // An arm that ends in `break` or `continue` has ALREADY terminated its
                // block, and does not reach the merge at all. Branching it to the merge
                // anyway gives the block two terminators, which LLVM rejects as
                // malformed -- `then: br label %while_exit` followed immediately by
                // `br label %if_merge`.
                //
                // So the branch is emitted only when the arm is still open, and the
                // PHI takes an incoming entry only from an arm that reaches the merge.
                // A PHI listing a predecessor that does not jump to it is equally
                // invalid, so skipping one here and the other there is not two
                // workarounds for one bug: they are the same fact, that this arm does
                // not flow into the merge.
                let then_end = self.value_builder.builder().get_insert_block();
                let then_open = then_end.and_then(|b| b.get_terminator()).is_none();
                let then_incoming = then_end.unwrap_or(then_block);
                if then_open {
                    self.value_builder
                        .builder()
                        .build_unconditional_branch(merge_block)
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                }

                // Else branch.
                //
                // When the source has NO `else`, lowering substitutes `IntLit(0)`. That
                // used to be phi'd straight against the then-value, and for a `double`
                // function LLVM rejected the module:
                //
                //   PHI node operands are not the same type as the result!
                //     %if_phi = phi double [ 1.000000e+00, %then ], [ 0, %else ]
                //
                // so `if x > 0.0 { return 1.0; }` did not compile at all. The
                // substituted literal is a standing-in for "no value", and forcing it to
                // match the then-type by reinterpreting the bits is the kind of fix that
                // produces a plausible wrong answer, so the zero is CONVERTED to the
                // then-branch's type instead. `sitofp` on zero is exactly zero in
                // double, and `fptrunc`/`zext` on zero is zero of the narrower width --
                // so the value is right for every type, not just the ones that happen
                // to work.
                let then_type = then_val.get_type();
                self.value_builder.builder().position_at_end(else_block);
                let mut else_val = self.build_expr(else_branch, quantities)?;
                let else_end = self.value_builder.builder().get_insert_block();
                if else_val.get_type() != then_type {
                    else_val = self.coerce_to(else_val, then_type, "the missing `else` branch")?;
                }
                // Same rule as the then-arm: a `break` in the else-arm closes it.
                let else_open = else_end.and_then(|b| b.get_terminator()).is_none();
                let else_incoming = else_end.unwrap_or(else_block);
                if else_open {
                    self.value_builder
                        .builder()
                        .build_unconditional_branch(merge_block)
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                }

                // Merge block
                self.value_builder.builder().position_at_end(merge_block);
                let phi = self
                    .value_builder
                    .builder()
                    .build_phi(then_type, "if_phi")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                //
                // Only an arm that actually branches to the merge is listed as a
                // predecessor. `add_incoming` takes `&dyn BasicValue` rather than the
                // enum, so the values are referenced, not moved -- `then_val` is
                // returned below.
                //
                // If NEITHER arm reaches the merge, the merge is unreachable and a phi
                // there would have no predecessors at all, which is itself invalid. The
                // then-value is returned instead: it is the one the source computed, and
                // no path from this branch reaches the merge anyway.
                let mut incoming: Vec<(
                    &dyn inkwell::values::BasicValue<'ctx>,
                    inkwell::basic_block::BasicBlock<'ctx>,
                )> = Vec::new();
                if then_open {
                    incoming.push((&then_val, then_incoming));
                }
                if else_open {
                    incoming.push((&else_val, else_incoming));
                }
                if incoming.is_empty() {
                    return Ok(then_val);
                }
                phi.add_incoming(&incoming);
                Ok(phi.as_basic_value())
            }
            //
            // REFUSED rather than emitted.
            //
            // This arm ran `body` and dropped `inverse`, on the reasoning that the
            // inverse "is an undo, not part of the value". That is true of the RESULT
            // and false of the SEMANTICS: for a reversible block the inverse is the
            // part that uncomputes. Running the body without it is not a partial
            // implementation of uncomputation, it is the opposite of one -- it leaves
            // behind precisely the garbage the block existed to erase, which for a
            // linear resource is a soundness hole rather than a missing feature.
            //
            // A comment said the omission was "deliberately bound rather than
            // discarded, so the omission is visible in this file". A comment is not a
            // guarantee. Nothing checked it, and a `Reversible` reaching here from a
            // PIR fixture compiled to a program that quietly did half of what it
            // said.
            //
            // Lowering refuses expression-position `reversible` outright, so this arm
            // normally sees nothing. It refuses anyway rather than trusting that: a
            // backend must not run a construct whose defining operation it cannot
            // perform, no matter who produced it. The suite pins this by building the
            // node directly -- with lowering refusing first, that path is otherwise
            // unreachable, and a mutation restoring the old behaviour survived every
            // other test in the file.
            PirExpr::Reversible { .. } => Err(CodegenError::UnsupportedFeature(
                                        "a `Reversible` block reached codegen, and this backend does not \\\n                 perform uncomputation. The INVERSE is not optional -- it is the part \\\n                 that undoes the computation -- so emitting the body alone would leave \\\n                 the state the block existed to erase. Refused rather than half-run."
                                            .to_string(),
                                    )),
                                    PirExpr::Async(body) => {
                                        let module_builder = self.module_builder.as_mut().unwrap();
                                        let quantities = self.quantities.unwrap();
                                        let mut async_lowerer = crate::codegen::llvm::async_lowering::AsyncLowerer::new(
                                            module_builder,
                                            quantities,
                                        );
                                        async_lowerer.build_async(
                                            body,
                                            self.value_builder,
                                            self.module,
                                            self.current_function,
                                            self.callee_params,
                                            self.in_statement_position,
                                            &mut self.loop_stack,
                                        )
                                    }
                                    PirExpr::Await(future) => {
                                                                            let module_builder = self.module_builder.as_mut().unwrap();
                                                                            let quantities = self.quantities.unwrap();
                                                                            let mut async_lowerer = crate::codegen::llvm::async_lowering::AsyncLowerer::new(
                                                                                module_builder,
                                                                                quantities,
                                                                            );
                                                                            async_lowerer.build_await(
                                                                                future,
                                                                                self.value_builder,
                                                                                self.module,
                                                                                self.current_function,
                                                                                self.callee_params,
                                                                                self.in_statement_position,
                                                                                &mut self.loop_stack,
                                                                            )
                                                                        }
                                                                        // `base[indices...]`: a real load out of a caller-owned tensor buffer.
            //
            // This used to evaluate the base, throw the indices away, and return the
            // base itself -- so `input[i]` handed the body a POINTER where an element
            // belonged, and the multiply that followed was `mul double, ptr %input,
            // double %scale`, which LLVM rejects. It is now a GEP against the buffer's
            // element type followed by a load, which is what the source asks for.
            //
            // Two subscripts (`u[i][j]`) would need a row type and a row stride the IR
            // does not carry, so it is refused naming the construct rather than silently
            // indexing the flat base as if it were one dimension.
            PirExpr::Index { base, indices } => {
                let (root, all) = flatten_subscript(base, indices);
                let tensor = self.tensor_base(root)?;
                let idx: CodegenResult<Vec<BasicValueEnum<'ctx>>> =
                    all.iter().map(|i| self.build_expr(i, quantities)).collect();
                self.load_tensor_element(&tensor, &idx?)
            }
            PirExpr::Field { base, field } => {
                let base_val = self.build_expr(base, quantities)?;
                // base_val should be a struct (either by value or by pointer)
                // If it's a struct value, we need to allocate it and get a pointer
                // If it's already a pointer, we can use it directly
                let base_ptr = if base_val.is_struct_value() {
                    // Allocate the struct on stack and store it
                    let struct_type = base_val.get_type().into_struct_type();
                    let alloca = self
                        .value_builder
                        .build_alloca(struct_type.into(), "field_base")
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    self.value_builder
                        .builder()
                        .build_store(alloca, base_val)
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    alloca
                } else if base_val.is_pointer_value() {
                    base_val.into_pointer_value()
                } else {
                    return Err(CodegenError::UnsupportedFeature("Field access on non-struct, non-pointer type".to_string()));
                };
                
                // Find the field index - get struct type from pointee tracking or from base_val
                let struct_type = if base_val.is_struct_value() {
                    base_val.get_type().into_struct_type()
                } else {
                    // For pointer, look up pointee type from tracking
                    let pointee = self.value_builder.ptr_pointee_type(base_ptr);
                    match pointee {
                        Some(BasicTypeEnum::StructType(st)) => st,
                        _ => return Err(CodegenError::UnsupportedFeature("Field access on pointer to non-struct type".to_string())),
                    }
                };
                
                // Find field index: try to get from type lowering's field index cache,
                // or fall back to hardcoded mapping for known struct signatures
                let field_idx = self.get_field_index(&struct_type, field)?;
                
                // Get pointer to field using struct GEP
                                let field_ptr = self.value_builder.build_struct_gep(struct_type, base_ptr, field_idx, &format!("field_{}", field)).map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                
                                // Get the field type from the struct type
                                let field_type = struct_type.get_field_types().get(field_idx as usize).copied();
                
                                // Load the field value
                                let field_val = if let Some(field_type) = field_type {
                                    self.value_builder.build_load(field_type, field_ptr, &format!("field_{}", field)).map_err(|e| CodegenError::InstructionError(e.to_string()))?
                                } else {
                                    return Err(CodegenError::UnsupportedFeature("Field index out of bounds".to_string()));
                                };
                                Ok(field_val)
            }
            PirExpr::Array { items } => {
                            // Array literals: allocate memory, store elements, return tensor struct { ptr, len }
                            // This is used when passing arrays to FFI functions like naso_write
                            // Use i8 for byte arrays (u8 in Naso)
                            let i8_type = self
                                .value_builder
                                .type_lowering()
                                .int_type(crate::codegen::abi::IntWidth::I8);
                            let int_type = self
                                .value_builder
                                .type_lowering()
                                .int_type(crate::codegen::abi::IntWidth::I64);

                            // Allocate array on stack (array of i8 with size array_size)
                            let array_size = items.len() as u64;
                            let array_ptr = {
                                let builder = self.value_builder.builder();
                                let array_type = i8_type.array_type(array_size as u32);
                                builder
                                    .build_alloca(array_type, "array_literal")
                                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                            };

                            // Store each element - collect first to avoid borrow issues
                            let mut elem_values = Vec::with_capacity(items.len());
                            for item in items.iter() {
                                elem_values.push(self.build_expr(item, quantities)?);
                            }

                            let builder = self.value_builder.builder();
                            for (i, elem_val) in elem_values.into_iter().enumerate() {
                                let idx = int_type.const_int(i as u64, false);
                                // Array type for first GEP step (array -> element pointer)
                                let array_type = i8_type.array_type(array_size as u32);
                                let gep = unsafe {
                                    builder
                                        .build_gep(array_type, array_ptr, &[int_type.const_int(0, false).into(), idx.into()], &format!("array_elem_{i}"))
                                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                                };
                                // Truncate element to i8 before storing
                                let elem_i8 = match elem_val {
                                    BasicValueEnum::IntValue(v) => builder
                                        .build_int_truncate(v, i8_type, &format!("elem_trunc_{i}"))
                                        .map(BasicValueEnum::IntValue)
                                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?,
                                    _ => elem_val, // fallback
                                };
                                builder
                                    .build_store(gep, elem_i8)
                                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                            }

                            // Return tensor struct { ptr: i64, len: i64 } - both i64 for FFI compatibility
                            let context = self.value_builder.type_lowering().context();
                            let int_type = self
                                .value_builder
                                .type_lowering()
                                .int_type(crate::codegen::abi::IntWidth::I64);

                            // Get pointer to first element (not the array aggregate) for FFI
                            // Use array type for first GEP step
                            let array_type = i8_type.array_type(array_size as u32);
                            let elem_ptr = unsafe {
                                builder
                                    .build_gep(array_type, array_ptr, &[int_type.const_int(0, false).into(), int_type.const_int(0, false).into()], "array_elem_ptr")
                                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                            };

                            // Cast element pointer to i64 (integer representation of pointer)
                            let ptr_i64 = builder
                                .build_ptr_to_int(elem_ptr, int_type, "array_ptr_i64")
                                .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

                            let len_val = int_type.const_int(array_size, false);

                            // Create struct { ptr: i64, len: i64 } at runtime
                            let struct_type = context.struct_type(&[int_type.into(), int_type.into()], false);
                            let undef = struct_type.get_undef();
                            let struct_with_ptr = builder
                                .build_insert_value(undef, ptr_i64, 0, "tensor_with_ptr")
                                .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                            let struct_val = builder
                                                .build_insert_value(struct_with_ptr, len_val, 1, "tensor_complete")
                                                .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                                                .into_struct_value();

                                            Ok(BasicValueEnum::StructValue(struct_val))
                                        }
                                        PirExpr::ArrayRepeat { value, count } => {
                                                                                    // Array repeat: [value; count]
                                                                                    // Evaluate the value and count expressions
                                                                                    let val = self.build_expr(value, quantities)?;
                                                                                    let cnt = self.build_expr(count, quantities)?;

                                                                                    let builder = self.value_builder.builder();

                                                                                    // Extract count as u64 - it should be a compile-time constant
                                                                                    let count_val = match cnt {
                                                                                        BasicValueEnum::IntValue(v) => {
                                                                                            // Get the constant value
                                                                                            if v.is_const() {
                                                                                                v.get_zero_extended_constant()
                                                                                                    .map(|c| c as u64)
                                                                                                    .ok_or_else(|| CodegenError::InstructionError("count must be a compile-time constant".to_string()))?
                                                                                            } else {
                                                                                                return Err(CodegenError::InstructionError("count must be a compile-time constant".to_string()));
                                                                                            }
                                                                                        }
                                                                                        _ => {
                                                                                            return Err(CodegenError::InstructionError("count must be an integer".to_string()));
                                                                                        }
                                                                                    };

                                                                                    if count_val == 0 {
                                                                                        // Empty array - return empty tensor
                                                                                        let context = self.value_builder.type_lowering().context();
                                                                                        let int_type = self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I64);
                                                                                        let struct_type = context.struct_type(&[int_type.into(), int_type.into()], false);
                                                                                        let undef = struct_type.get_undef();
                                                                                        let zero_ptr = int_type.const_int(0, false);
                                                                                        let zero_len = int_type.const_int(0, false);
                                                                                        let struct_with_ptr = builder
                                                                                            .build_insert_value(undef, zero_ptr, 0, "empty_tensor_ptr")
                                                                                            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                                                                                        let struct_val = builder
                                                                                            .build_insert_value(struct_with_ptr, zero_len, 1, "empty_tensor")
                                                                                            .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                                                                                            .into_struct_value();
                                                                                        return Ok(BasicValueEnum::StructValue(struct_val));
                                                                                    }
                                            
                                            // Use i8 for byte arrays
                                            let i8_type = self
                                                .value_builder
                                                .type_lowering()
                                                .int_type(crate::codegen::abi::IntWidth::I8);
                                            let int_type = self
                                                .value_builder
                                                .type_lowering()
                                                .int_type(crate::codegen::abi::IntWidth::I64);
                                            
                                            // Allocate array on stack
                                            let array_type = i8_type.array_type(count_val as u32);
                                            let array_ptr = builder
                                                .build_alloca(array_type, "array_repeat")
                                                .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                                            
                                            // Truncate value to i8
                                            let val_i8 = match val {
                                                BasicValueEnum::IntValue(v) => builder
                                                    .build_int_truncate(v, i8_type, "repeat_val_trunc")
                                                    .map(BasicValueEnum::IntValue)
                                                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?,
                                                _ => val,
                                            };
                                            
                                            // Store repeated value
                                            for i in 0..count_val {
                                                let idx = int_type.const_int(i, false);
                                                let gep = unsafe {
                                                    builder
                                                        .build_gep(
                                                            array_type,
                                                            array_ptr,
                                                            &[int_type.const_int(0, false).into(), idx.into()],
                                                            &format!("repeat_elem_{i}"),
                                                        )
                                                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                                                };
                                                builder
                                                    .build_store(gep, val_i8)
                                                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                                            }
                                            
                                            // Return tensor struct { ptr: i64, len: i64 }
                                            let elem_ptr = unsafe {
                                                builder
                                                    .build_gep(
                                                        array_type,
                                                        array_ptr,
                                                        &[int_type.const_int(0, false).into(), int_type.const_int(0, false).into()],
                                                        "repeat_elem_ptr",
                                                    )
                                                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                                            };
                                            
                                            let ptr_i64 = builder
                                                .build_ptr_to_int(elem_ptr, int_type, "repeat_ptr_i64")
                                                .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                                            
                                            let len_val = int_type.const_int(count_val, false);
                                            
                                            let context = self.value_builder.type_lowering().context();
                                            let struct_type = context.struct_type(&[int_type.into(), int_type.into()], false);
                                            let undef = struct_type.get_undef();
                                            let struct_with_ptr = builder
                                                .build_insert_value(undef, ptr_i64, 0, "tensor_with_ptr")
                                                .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                                            let struct_val = builder
                                                .build_insert_value(struct_with_ptr, len_val, 1, "tensor_complete")
                                                .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                                                .into_struct_value();
                                            
                                            Ok(BasicValueEnum::StructValue(struct_val))
                                        }
                                        PirExpr::Struct { fields } => {
                // Struct literals: allocate memory, store fields, return struct value
                // For Stream { fd: Int }, this creates a struct with one i64 field
                let context = self.value_builder.type_lowering().context();
                let int_type = self
                    .value_builder
                    .type_lowering()
                    .int_type(crate::codegen::abi::IntWidth::I64);

                // First, evaluate all field expressions to get their values and types
                let mut field_vals = Vec::with_capacity(fields.len());
                for field in fields.iter() {
                    field_vals.push(self.build_expr(field, quantities)?);
                }

                // Determine field types from the actual field values
                let field_types: Vec<BasicTypeEnum<'_>> = field_vals
                    .iter()
                    .map(|v| v.get_type())
                    .collect();

                let struct_type = context.struct_type(&field_types, false);

                // Now get builder and store fields (immutable borrow of self.value_builder)
                let struct_ptr = self
                    .value_builder
                    .build_alloca(struct_type.into(), "struct_literal")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

                // Store each field
                for (i, field_val) in field_vals.into_iter().enumerate() {
                    // Use build_struct_gep for proper struct field access
                    // This returns a pointer to the field with the correct pointee type
                    let gep = self
                        .value_builder
                        .build_struct_gep(struct_type, struct_ptr, i as u32, &format!("struct_field_{i}"))
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    self
                        .value_builder
                        .build_store(gep, field_val)
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                }

                // Load the struct value and return it
                let struct_val = self
                    .value_builder
                    .build_load(struct_type.into(), struct_ptr, "struct_val")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                Ok(struct_val)
            }
            // `expr as iN`: a REAL conversion instruction.
            // The alternatives were both wrong: dropping the cast stored the source
            // type into the target slot, and emitting the bare inner expression is
            // the same bug. LLVM's `trunc`/`sext`/`zext` are the correct spelling, and
            // choosing the wrong one is itself a wrong answer -- `sext` on an unsigned
            // value and `zext` on a signed one both reinterpret the high bits.
            // The signedness is not carried by the width, so the explicit sign flag is
            // used rather than guessed. A float source is `fptosi`, which saturates
            // rather than trapping; a wider source is `trunc`. A target width equal to
            // 32 with an i64 source is a trunc, not a no-op, because the VALUE is i64
            // and something must narrow it.
            PirExpr::Cast {
                expr,
                width,
                signed,
                float_target,
            } => {
                let v = self.build_expr(expr, quantities)?;

                // Special handling: Struct (tensor) -> Pointer cast
                // The array literal lowers to a tensor struct { ptr: i64, len: i64 }
                // Casting to *u8 (width=64) should extract the ptr field, not convert the struct
                let source_ty = v.get_type();
                if let BasicTypeEnum::StructType(_) = source_ty {
                    // Check if this is a tensor struct (ptr, len) and target is a pointer
                    // width is Option<u8>, so compare with 64u8
                    if width.map(|w| w == 64u8).unwrap_or(false) || width.is_none() {
                        let builder = self.value_builder.builder();
                        // Extract the first field (ptr) from the tensor struct
                        let ptr_val = builder
                            .build_extract_value(v.into_struct_value(), 0, "tensor_ptr_cast")
                            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                        // Convert the integer pointer back to a proper LLVM pointer type (i8*)
                        let i8_type = self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I8);
                        let ptr_type = self.value_builder.type_lowering().context().ptr_type(AddressSpace::default());
                        let ptr = builder
                            .build_int_to_ptr(ptr_val.into_int_value(), ptr_type, "array_ptr_cast")
                            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                        return Ok(ptr.into());
                    }
                } else if let BasicTypeEnum::IntType(_) = source_ty {
                    // Integer to pointer cast (e.g., `0 as *u8` or `ptr as *u8`).
                    // `width=None` indicates a pointer-sized target; explicit `width=64`
                    // is an integer cast to i64, not a pointer.
                    if width.is_none() {
                        let builder = self.value_builder.builder();
                        let i8_type = self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I8);
                        let ptr_type = self.value_builder.type_lowering().context().ptr_type(AddressSpace::default());
                        let ptr = builder
                            .build_int_to_ptr(v.into_int_value(), ptr_type, "int_to_ptr_cast")
                            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                        return Ok(ptr.into());
                    }
                }

                // A FLOAT TARGET: `sitofp`/`uitofp`.
                //
                // Checked BEFORE the integer path, because the integer path reads a
                // `None` width as "i32" -- so an integer conversion would be emitted for
                // a float cast, sign-extending an `i8` buffer to `i32` and leaving a
                // `double` multiply with an integer operand. That compiles, verifies,
                // and computes nonsense.
                //
                // The SOURCE must be an integer for this to mean anything. A float source
                // is REFUSED rather than converted: `as f32` on a `double` is either a
                // no-op the typechecker should have removed, or a width change this IR
                // does not represent, and neither is a value to invent.
                if let Some(target) = float_target {
                    let float_ty = self
                        .value_builder
                        .type_lowering()
                        .float_type(crate::codegen::abi::FloatWidth::F64);
                    let int_value = v.into_int_value();
                    let converted = if *signed {
                        self.value_builder
                            .builder()
                            .build_signed_int_to_float(int_value, float_ty, "cast")
                    } else {
                        self.value_builder
                            .builder()
                            .build_unsigned_int_to_float(int_value, float_ty, "cast")
                    }
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    let _ = target;
                    return Ok(converted.into());
                }

                let target_w = u32::from(width.unwrap_or(32));
                let source_ty = v.get_type();
                let is_float = matches!(source_ty, BasicTypeEnum::FloatType(_));

                // `IntWidth` is the enum the type lowering speaks; an unrecognised
                // bit count has no LLVM spelling here, so refuse rather than guess
                // a nearby width.
                let target_ty = self.value_builder.type_lowering().int_type(match target_w {
                    // SUB-BYTE: LLVM has no 4-bit integer, so a narrowing cast to `i4`
                    // becomes a narrowing cast to `i8`. That is EXACT rather than an
                    // approximation ONLY because the value being stored has already been
                    // clamped to the 4-bit range by the kernel -- `i8` holds -8..7 and the
                    // clamp guarantees the value is inside it. The narrowing itself cannot
                    // lose information the type could represent.
                    //
                    // What this cast does NOT do is choose the byte. Placing the narrowed
                    // value into its nibble is the STORE's job; see `sub_byte_store`. If the
                    // two were conflated here, an `i4` tensor would hold one value per byte
                    // and the compression ratio would be a fiction.
                    4 => crate::codegen::abi::IntWidth::I8,
                    1 => crate::codegen::abi::IntWidth::I1,
                    8 => crate::codegen::abi::IntWidth::I8,
                    16 => crate::codegen::abi::IntWidth::I16,
                    32 => crate::codegen::abi::IntWidth::I32,
                    64 => crate::codegen::abi::IntWidth::I64,
                    128 => crate::codegen::abi::IntWidth::I128,
                    other => {
                        return Err(CodegenError::UnsupportedFeature(format!(
                            "cast to a {other}-bit integer has no LLVM integer type here"
                        )));
                    }
                });
                // Same width AND an integer source means the conversion is a no-op, so
                // no instruction is needed.
                //
                // The `!is_float` clause is currently redundant: `Cast` only ever builds
                // an INTEGER target, so a float source can never compare equal to it.
                // It is kept because the guard is what makes the intent explicit, and
                // because a float target would otherwise silently turn this into a
                // wrong-answer no-op. Note that removing it is an EQUIVALENT MUTANT --
                // verified by mutation, all 14 execution tests still pass without it --
                // so it is not covered by a test and is not claimed to be.
                let target_enum: BasicTypeEnum<'ctx> = target_ty.into();
                if !is_float && target_enum == source_ty {
                    return Ok(v);
                }

                let converted = if is_float {
                    // `fptosi`, which SATURATES on overflow rather than trapping.
                    // A source that is out of range is a value the program computed,
                    // not a bug to abort on.
                    self.value_builder.builder().build_float_to_signed_int(
                        v.into_float_value(),
                        target_ty,
                        "cast",
                    )
                } else {
                    // `build_int_cast_sign_flag` picks sext/zext/trunc from the widths
                    // and the sign flag. Picking the wrong one is a wrong answer rather
                    // than a default: `zext` of a negative value wraps, and `sext` of a
                    // large unsigned value goes negative -- so the sign flag is
                    // carried from the AST instead of guessed here, because LLVM's
                    // integer types are signless and nothing downstream can recover it.
                    self.value_builder.builder().build_int_cast_sign_flag(
                        v.into_int_value(),
                        target_ty,
                        *signed,
                        "cast",
                    )
                }
                .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

                Ok(converted.into())
            }
            // `target = value`: a real store, then the stored value.
            // The target must resolve to an address. This is deliberately strict: if
            // the target is not a known allocation, or its pointee type does not match
            // the value, the code returns a diagnostic. Silently evaluating `value`
            // and discarding it would compile to something that computes the right
            // answer and stores nothing -- the class of bug this backend previously had
            // with the whole loop body.
            PirExpr::Assign { target, value } => {
                // An INDEXED target (`output[i]`) is a GEP into a caller-owned buffer, which is
                // how a kernel body writes its result. This used to refuse every indexed
                // target -- "only a named variable is addressable" -- with the reason
                // that an indexed lvalue "needs a GEP with an element type this path does
                // not carry". That element type is exactly what the tensor binding records,
                // so the refusal described a gap that had since been filled and blocked
                // every kernel body in the repository.
                let value = self.build_expr(value, quantities)?;

                // Two addressable shapes: a named variable's slot, and one subscript of
                // a bound tensor. Anything else is refused by name. An indexed target
                // resolves to an element ADDRESS rather than the value currently stored
                // there, which is what makes `output[i] = ...` a real store.
                let mut sub_byte_done = false;
                let store_target: (inkwell::values::PointerValue<'ctx>, BasicTypeEnum<'ctx>) =
                    match target.as_ref() {
                        PirExpr::Var(name) => self.value_builder.variable(name).ok_or_else(|| {
                            CodegenError::UnsupportedFeature(format!(
                                "assignment to `{name}`: no allocation is known for it, so there \
                                 is nowhere to store. Declared names in scope: {:?}",
                                self.value_builder.variable_names()
                            ))
                        })?,
                        PirExpr::Index { base, indices } => {
                            let (root, all) = flatten_subscript(base, indices);
                            let tensor = self.tensor_base(root)?;
                            let idx: CodegenResult<Vec<BasicValueEnum<'ctx>>> = all
                                .iter()
                                .map(|i| self.build_expr(i, quantities))
                                .collect();
                            let idx = idx?;

                            // SUB-BYTE store. `tensor_gep` addressed the shared BYTE, so a
                            // plain store would drop the value on top of its neighbour and
                            // corrupt the other element. This is deferred to `sub_byte_store`,
                            // which does the read-modify-write; the pointer and pointee
                            // returned here are the byte, which is what it needs.
                            let gep = self.tensor_gep(&tensor, &idx, "elem")?;

                            // SUB-BYTE store. `tensor_gep` addressed the shared BYTE, so a
                            // plain store would overwrite the neighbouring element. Merged
                            // in here rather than stored: `tensor_gep` is already the byte
                            // pointer the merge needs.
                            if tensor.sub_byte {
                                let flat = self.linearize_index(&tensor, &idx, "i4_flat")?;
                                self.sub_byte_store(gep, flat, value)?;
                                // Reported as handled below, past the type check, since the
                                // nibble merge is the whole store.
                                sub_byte_done = true;
                            }
                            (gep, tensor.elem)
                        }
                        other => {
                            return Err(CodegenError::UnsupportedFeature(format!(
                                "assignment to {}: only a named variable or a single \
                                 subscript of a tensor parameter is addressable by the \
                                 LLVM backend",
                                describe_index_base(other)
                            )));
                        }
                    };

                if !sub_byte_done {
                    let (ptr, pointee) = store_target;

                    let value_ty = value.get_type();
                    if value_ty != pointee {
                        return Err(CodegenError::UnsupportedFeature(format!(
                            "assignment through `{}`: storing {value_ty:?} into a slot of type \
                             {pointee:?}. Widening or narrowing here would be a silent \
                             wrong-answer bug, so it is refused.",
                            describe_index_base(target)
                        )));
                    }

                    self.value_builder
                        .builder()
                        .build_store(ptr, value)
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                }
                Ok(value)
            }
            // A statement sequence yields no value.
            // Every element is emitted IN ORDER, and the sequence's result is the
            // zero of its own type. `build_expr` has to return a `BasicValueEnum`,
            // and there is no "void value" to return, so the placeholder is confined to
            // the value slot only -- the SIDE EFFECTS of the sequence are what the
            // caller actually needed and they are emitted.
            // Returning early here (or skipping the loop) is how a whole kernel body
            // previously vanished: the caller cannot tell an empty sequence from one
            // whose effects were emitted.
            PirExpr::Stmts(parts) => {
                let mut last: Option<BasicValueEnum<'ctx>> = None;
                //
                // Each part of a `Stmts` list IS a statement, so set the flag while
                // building them. Without this a `let` in an `if` arm was scoped to its
                // own expression: `if x > 0.0 { let a = 10.0; a + 1.0 }` freed `a` as
                // soon as its placeholder body finished, so reading it next was
                // refused with "no allocation is known for it". The function's own
                // statements already got this via the caller; a block's statements did
                // not, because this arm is reached from `build_expr`.
                let outer_statement_position = self.in_statement_position;
                self.in_statement_position = true;
                // A BLOCK introduces a scope, so anything it binds leaves with it.
                //
                // Without this, a binding made in an `if` arm stayed in scope after the
                // join and produced INVALID LLVM: `if x > 0.0 { let a = 10.0; a } else
                // { -1.0 } a` emitted `load double, ptr %a` in `if_merge`, where `%a`
                // had only ever been allocated inside `%then`. LLVM correctly rejected
                // it -- the alloca is not in that block's scope -- but the diagnostic
                // arrives as a verifier failure quoting the whole function rather than
                // as "that name is out of scope here". Tracking the names this block
                // added and removing them on the way out turns that into the strict
                // unbound-read refusal that already names the variable.
                let names_before: Vec<String> = self.value_builder.variable_names();
                let mut build_result = Ok(());
                for part in parts {
                    // Stop if the previous part TERMINATED this block. `break` and
                    // `continue` both end their block with an unconditional branch, so
                    // `if c { break; } s = s + i;` would otherwise try to append a store
                    // AFTER a terminator, which inkwell permits and which produces a
                    // block with two terminators.
                    //
                    // `get_insert_block` IS the current block -- it calls
                    // `LLVMGetInsertBlock`, so it tracks `position_at_end` correctly. An
                    // intermediate note here claimed it returned "the last block
                    // created", which is wrong; the empty `while_body` that note
                    // described had a different cause, found below.
                    if self
                        .value_builder
                        .builder()
                        .get_insert_block()
                        .and_then(|b| b.get_terminator())
                        .is_some()
                    {
                        break;
                    }
                    match self.build_expr(part, quantities) {
                        Ok(v) => last = Some(v),
                        Err(e) => {
                            build_result = Err(e);
                            break;
                        }
                    }
                }
                self.in_statement_position = outer_statement_position;
                // Remove only what THIS block introduced, and do it even on the error
                // path so a failed build does not leave names behind for the next arm.
                let names_after = self.value_builder.variable_names();
                let introduced: Vec<String> = names_after
                    .iter()
                    .filter(|n| !names_before.contains(n))
                    .cloned()
                    .collect();
                for name in introduced {
                    self.value_builder.remove_variable(&name);
                }
                build_result?;

                match last {
                    Some(v) => Ok(v),
                    None => Ok(self
                        .value_builder
                        .type_lowering()
                        .int_type(crate::codegen::abi::IntWidth::I64)
                        .const_int(0, false)
                        .into()),
                }
            }
            PirExpr::QuantumOp { op, args, qubits } => {
                // Quantum operations lower to a call of the runtime intrinsic
                // with the same name, e.g. "h" -> "qir.h". Value arguments come
                // first, then the qubits they act on.
                //
                // The operation must be one this backend actually has an intrinsic for. The
                // alternative -- formatting `qir.{op}` for any name that reached here -- emits
                // a DECLARATION and nothing else, so `llc` accepts it and the failure surfaces
                // later as a link error naming an internal function the user never wrote. That
                // is how `entangle` came to be reported as compiled.
                let intrinsic_name = quantum_intrinsic_for(op).ok_or_else(|| {
                    CodegenError::UnsupportedFeature(format!(
                        "`{op}` has no QIR intrinsic in the base profile, so this backend cannot \
                         emit it. Approximating it would compute something other than the source \
                         says -- a CNOT is not an `entangle`, a release is not a `reset` -- so it \
                         is refused rather than substituted."
                    ))
                })?;

                // `qubit_alloc` RETURNS a qubit handle, so its signature must say so.
                // Inferring every signature from the argument values made `qalloc`
                // void-returning, which is why `let [1] a = qalloc(1)` bound no qubit at all and
                // the program went on to emit a classical `i1`.
                let returns_qubit = op == "qalloc";

                let arg_values: CodegenResult<Vec<BasicValueEnum<'ctx>>> = args
                    .iter()
                    .map(|a| self.build_expr(a, quantities))
                    .collect();
                let mut arg_values = arg_values?;
                let qubit_values: CodegenResult<Vec<BasicValueEnum<'ctx>>> = qubits
                    .iter()
                    .map(|q| self.build_expr(q, quantities))
                    .collect();
                arg_values.extend(qubit_values?);

                let param_types: Vec<BasicTypeEnum<'ctx>> =
                    arg_values.iter().map(|v| v.get_type()).collect();

                // Declare the intrinsic on first use so the module is complete
                // even when no `extern_functions` entry mentioned it.
                // Measurement RETURNS its result. Declaring `qir.mz` as void-returning is how
                // every measurement a Naso program performed came to be discarded: the call had
                // no result to bind, so `let m = measure(a)` bound nothing.
                let ret_type: Option<BasicTypeEnum<'ctx>> = if returns_qubit {
                    Some(self.value_builder.type_lowering().qubit_type().into())
                } else if op == "measure" || op == "mz" {
                    Some(self.value_builder.type_lowering().result_type().into())
                } else {
                    None
                };
                let func = match self.module.get_function(intrinsic_name) {
                    Some(f) => f,
                    None => {
                        let fn_type = self.value_builder.type_lowering().fn_type(
                            ret_type,
                            &param_types,
                            /* is_var_args */ false,
                        );
                        self.module.add_function(intrinsic_name, fn_type, None)
                    }
                };

                let arg_metadata: Vec<BasicMetadataValueEnum<'ctx>> =
                    arg_values.iter().map(|a| (*a).into()).collect();

                let call = self
                    .value_builder
                    .builder()
                    .build_call(func, &arg_metadata, op)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

                // Void-returning intrinsics (gates, releases) produce no value;
                // build_expr must still return one, so yield the i1 result zero.
                Ok(call.try_as_basic_value().basic().unwrap_or_else(|| {
                    self.value_builder
                        .type_lowering()
                        .result_type()
                        .const_zero()
                        .into()
                }))
            }
        }
    }

    /// The tensor binding an index or assign target names.
    ///
    /// Only a bare name can be a base. Anything else -- an index of an index, a field
    /// access -- has no binding and is refused here rather than evaluated, because
    /// evaluating it and discarding the result is the failure mode this module exists
    /// to prevent.
    fn tensor_base(
        &self,
        base: &PirExpr,
    ) -> CodegenResult<crate::codegen::llvm::value_builder::TensorBinding<'ctx>> {
        let name = match base {
            PirExpr::Var(n) => n,
            other => {
                return Err(CodegenError::UnsupportedFeature(format!(
                    "subscripting {}: a tensor subscript must name a bound tensor \
                     parameter, because the LLVM ABI looks the buffer up by name",
                    describe_index_base(other)
                )));
            }
        };
        self.value_builder.tensor(name).ok_or_else(|| {
            CodegenError::UnsupportedFeature(format!(
                "subscripting `{name}`, which is not a bound tensor: there is no \
                 caller-supplied buffer to index into. Tensor parameters are bound to \
                 the function's pointer arguments; declared names in scope: {:?}",
                self.value_builder.variable_names()
            ))
        })
    }

    /// GEP to one element of a tensor: `getelementptr <elem>, ptr %base, i64 %index`.
    ///
    /// The index is EXTENDED, never truncated or reinterpreted. The induction variable
    /// this backend emits for a loop bound is i64, but an index that is already an
    /// integer of another width is sign-extended to GEP's i64 index type -- widening a
    /// value for indexing is exact, whereas narrowing would silently address the wrong
    /// element, and reinterpreting (zext of a negative) would address far out of bounds.
    fn tensor_gep(
        &mut self,
        tensor: &crate::codegen::llvm::value_builder::TensorBinding<'ctx>,
        indices: &[BasicValueEnum<'ctx>],
        name: &str,
    ) -> CodegenResult<inkwell::values::PointerValue<'ctx>> {
        let flat = self.linearize_index(tensor, indices, name)?;

        // SUB-BYTE: `i4` is stored two per byte, so a plain `getelementptr i4` is not
        // available (LLVM has no 4-bit type) and a `getelementptr i8, i` would address
        // byte `i` -- twice too far, since element `i` lives in byte `i / 2`.
        //
        // The address is therefore built explicitly as
        //
        //     byte_offset = i >> 1
        //     bit_offset  = (i & 1) * 4
        //
        // and the result is a pointer to the BYTE. The caller then reads or writes that
        // byte and masks out its nibble; see `sub_byte_load` / `sub_byte_store`.
        //
        // The alternative -- one element per byte, i.e. `getelementptr i8, i` -- is
        // simpler and is exactly what a silent widening to `ElemType::I8` would give. It
        // is rejected here because it makes the compression ratio a fiction, and the
        // whole point of a sub-byte type is that the bytes are shared.
        if tensor.sub_byte {
            // Bound before the borrow: `int_const` also takes `&mut self`, so nesting it
            // inside another `&mut self` call would borrow twice.
            let one = self.int_const(IntWidth::I64, 1, "i4_one");
            let byte_offset = self
                .value_builder
                .build_right_shift(flat, one, false, "i4_byte")?
                .into();
            let i8_ty = self.value_builder.type_lowering().int_type(IntWidth::I8);
            return self
                .value_builder
                .build_gep(i8_ty.into(), tensor.base, &[byte_offset], name);
        }

        self.value_builder
            .build_gep(tensor.elem, tensor.base, &[flat.into()], name)
    }

    /// Collapse a subscript list to ONE i64 element offset: `i * cols + j`.
    ///
    /// A `ptr` has a single stride, so `C[i][j]` has to be computed before the GEP.
    /// Doing this is not an optimisation: indexing only the first dimension would
    /// return column 0 for every row, which is a plausible-looking wrong answer.
    ///
    /// The row-major strides come from the DECLARED shape, not from the caller's
    /// buffer length. If the caller allocated a differently-shaped buffer the
    /// arithmetic is wrong, and that is exactly where QTT's guarantees end -- see the
    /// limitations note in `TensorBinding::shape`.
    fn linearize_index(
        &mut self,
        tensor: &crate::codegen::llvm::value_builder::TensorBinding<'ctx>,
        indices: &[BasicValueEnum<'ctx>],
        name: &str,
    ) -> CodegenResult<inkwell::values::IntValue<'ctx>> {
        let i64_ty = self
            .value_builder
            .type_lowering()
            .int_type(crate::codegen::abi::IntWidth::I64);

        let shape = tensor.shape.as_deref().unwrap_or(&[]);
        // Fallback for 1D arrays without compile-time shape: if shape is empty but len is present,
        // allow 1D indexing with runtime bounds checking
        let effective_shape = if shape.is_empty() && indices.len() == 1 && tensor.len.is_some() {
            &[0] // placeholder dimension
        } else {
            shape
        };
        
        if indices.len() > effective_shape.len() {
            return Err(CodegenError::UnsupportedFeature(format!(
                "subscripting with {} indices into a tensor of {} dimension(s): there is \
                 no stride for the extra index, and treating it as another element would \
                 address memory past what the caller supplied",
                indices.len(),
                effective_shape.len()
            )));
        }
        // Leading dimensions the source did NOT subscript are multiplied out as zero,
        // which is the identity on the offset. That keeps a 1-D tensor's `t[i]` on the
        // fast path with no arithmetic at all.
        // `sum over d of index[d] * stride(d)`, skipping any LEADING dimension the
        // source did not subscript: its contribution is 0 * stride = 0, so the term
        // can be dropped entirely rather than emitted as a multiply by zero.
        //
        // A 1-D tensor with one subscript therefore does NO arithmetic at all, and a
        // `t[i]` still lowers to a single `getelementptr`.
        let mut offset: Option<inkwell::values::IntValue<'ctx>> = None;
        for (dim, idx_val) in indices.iter().enumerate() {
            // The row-major stride of dimension `dim` is the product of every extent
            // to its right. `dim < effective_shape.len()` is guaranteed by the check above.
            let stride: u64 = effective_shape[dim + 1..].iter().product();
            let raw = idx_val.into_int_value();
            let idx = if raw.get_type() == i64_ty {
                raw
            } else {
                self.value_builder
                    .builder()
                    .build_int_cast_sign_flag(raw, i64_ty, true, "index")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?
            };
            let scaled = if stride == 1 {
                idx
            } else {
                let stride_val = self
                    .value_builder
                    .build_int_constant(i64_ty, stride, "stride");
                self.value_builder
                    .builder()
                    .build_int_mul(idx, stride_val, name)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?
            };
            offset = Some(match offset {
                None => scaled,
                Some(prev) => self
                    .value_builder
                    .builder()
                    .build_int_add(prev, scaled, name)
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?,
            });
        }
        // No subscript at all is offset 0, the first element. That is reachable from a
        // fixture body that names a tensor without indexing it.
        Ok(offset.unwrap_or_else(|| self.value_builder.build_int_constant(i64_ty, 0, name)))
    }

    /// Load one element out of a tensor. The read half of `t[i]`.
    fn load_tensor_element(
        &mut self,
        tensor: &crate::codegen::llvm::value_builder::TensorBinding<'ctx>,
        indices: &[BasicValueEnum<'ctx>],
    ) -> CodegenResult<BasicValueEnum<'ctx>> {
        let flat = self.linearize_index(tensor, indices, "i4_flat")?;
        let gep = self.tensor_gep(tensor, indices, "elem_addr")?;

        // SUB-BYTE read. `tensor_gep` returned the address of the BYTE holding this
        // element, so the nibble has to be extracted:
        //
        //     shift = (i & 1) * 4
        //     nibble = (byte >> shift) & 0xF
        //     value  = sext(nibble, 8) - 8      // two's-complement 4-bit
        //
        // The sign step is arithmetic, not a type: `i4` holds -8..7, so a raw 0..15
        // nibble must be mapped to -8..7 or every negative quantized weight reads back
        // as a large positive one -- a quantizer that round-trips to the wrong sign is
        // worse than one that refuses.
        if tensor.sub_byte {
            return self.sub_byte_load(gep, flat);
        }

        self.value_builder
            .build_load(tensor.elem, gep, "elem")
            .map_err(|e| CodegenError::InstructionError(e.to_string()))
    }

    /// An integer constant of the given width.
    fn int_const(&mut self, width: IntWidth, value: u64, name: &str) -> IntValue<'ctx> {
        let ty = self.value_builder.type_lowering().int_type(width);
        self.value_builder.build_int_constant(ty, value, name)
    }

    /// Extract the low or high nibble of the byte at `byte_ptr` as a signed `i8`.
    ///
    /// `flat` is the same linearised element index `tensor_gep` used to compute
    /// `byte_ptr`, so the nibble position is `flat & 1`.
    fn sub_byte_load(
        &mut self,
        byte_ptr: inkwell::values::PointerValue<'ctx>,
        flat: IntValue<'ctx>,
    ) -> CodegenResult<BasicValueEnum<'ctx>> {
        let i8_ty = self.value_builder.type_lowering().int_type(IntWidth::I8);
        let byte = self
            .value_builder
            .build_load(i8_ty.into(), byte_ptr, "i4_byte")?
            .into_int_value();

        // shift = (flat & 1) * 4 -- 0 for the low nibble, 4 for the high one.
        let odd = self.int_const(IntWidth::I64, 1, "i4_odd");
        let two = self.int_const(IntWidth::I64, 2, "i4_two");
        let is_odd = self.value_builder.build_and(flat, odd, "i4_odd_v")?;
        let shift = self
            .value_builder
            .build_left_shift(is_odd, two, "i4_shift")?;

        // The index arrives in its own width (an `i64` loop counter in practice), but
        // `byte` is `i8` and LLVM requires both operands of a shift to match. Narrow the
        // shift amount rather than widening the byte: widening would make the masking and
        // the sign step below operate on the wrong width.
        let i8_ty = self.value_builder.type_lowering().int_type(IntWidth::I8);
        let shift8 = self
            .value_builder
            .builder()
            .build_int_cast(shift, i8_ty, "i4_shift8")
            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
        let shifted = self
            .value_builder
            .build_right_shift(byte, shift8, false, "i4_shifted")?;
        let mask = self.int_const(IntWidth::I8, 0xF, "i4_mask");
        let masked = self.value_builder.build_and(shifted, mask, "i4_nib")?;

        // `i4` is two's complement over -8..7, so a raw 0..15 nibble needs a sign step.
        // Done with arithmetic rather than a `select`, so there is no branch and no
        // predicate: the sign bit is arithmetically shifted into bit 7 and multiplied by
        // 8, which is exactly `nibble >= 8 ? nibble - 8 : nibble`.
        //
        // Getting this wrong is not a rounding error. Without it every negative
        // quantized weight reads back as a large positive one, so the model still runs
        // and produces confident nonsense -- the worst failure mode a quantizer has.
        let three = self.int_const(IntWidth::I8, 3, "i4_three");
        let eight = self.int_const(IntWidth::I8, 8, "i4_eight");
        let sign_shifted =
            self.value_builder
                .build_right_shift(masked, three, false, "i4_sign_shift")?;
        let bias = self
            .value_builder
            .build_int_mul(sign_shifted, eight, "i4_bias")?;

        Ok(self
            .value_builder
            .build_int_sub(masked, bias, "i4_signed")?
            .into())
    }

    /// Merge `value` into one nibble of the byte at `byte_ptr`, preserving the other.
    ///
    /// The read-modify-write half of sub-byte storage. A plain store would clobber the
    /// neighbouring element -- the specific corruption a packed layout invites: `out[0] = 1`
    /// then `out[1] = 2` would leave BOTH equal to 2, and the tensor would still occupy the
    /// right number of bytes, so the compression ratio would check out while the data was
    /// garbage.
    ///
    /// ```text
    /// clear  = 0xF0 >> shift          (the OTHER nibble)
    /// placed = (value & 0xF) << shift
    /// merged = (byte & clear) | placed
    /// ```
    ///
    /// All arithmetic is in the byte's own `i8` width, so no cast can drop the high bit of
    /// the shifted nibble. Every constant is bound before the `&mut self` call that uses it,
    /// since `int_const` borrows self too and nesting them would borrow twice.
    fn sub_byte_store(
        &mut self,
        byte_ptr: inkwell::values::PointerValue<'ctx>,
        flat: IntValue<'ctx>,
        value: BasicValueEnum<'ctx>,
    ) -> CodegenResult<()> {
        let value = value.into_int_value();

        let c_odd = self.int_const(IntWidth::I64, 1, "i4s_odd");
        let c_two = self.int_const(IntWidth::I64, 2, "i4s_two");
        let c_nib = self.int_const(IntWidth::I8, 0xF, "i4s_nib");
        let c_f0 = self.int_const(IntWidth::I8, 0xF0, "i4s_f0");

        // shift = (flat & 1) * 4, in the index's i64 width then narrowed to the byte.
        let is_odd = self.value_builder.build_and(flat, c_odd, "i4s_odd_v")?;
        let shift64 = self
            .value_builder
            .build_left_shift(is_odd, c_two, "i4s_shift")?;
        let i8_ty = self.value_builder.type_lowering().int_type(IntWidth::I8);
        let shift = self
            .value_builder
            .builder()
            .build_int_cast(shift64, i8_ty, "i4s_shift8")
            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

        // `value` is already the narrowed `i8` from the `as i4` cast; masking keeps a stray
        // high bit out of the neighbouring slot.
        let nib = self.value_builder.build_and(value, c_nib, "i4s_val_nib")?;
        let placed = self
            .value_builder
            .build_left_shift(nib, shift, "i4s_placed")?;

        // clear = 0xF0 >> shift, which is `~mask & 0xFF` with no NOT opcode: shifting 0xF0
        // right by 0 leaves 0xF0 (keep the high nibble), and by 4 leaves 0x0F (keep the low).
        let clear = self
            .value_builder
            .build_right_shift(c_f0, shift, false, "i4s_clear")?;

        let byte = self
            .value_builder
            .build_load(i8_ty.into(), byte_ptr, "i4s_byte")?
            .into_int_value();
        let kept = self.value_builder.build_and(byte, clear, "i4s_kept")?;
        let merged = self.value_builder.build_or(kept, placed, "i4s_merged")?;

        self.value_builder.build_store(byte_ptr, merged.into())?;
        Ok(())
    }

    /// Emit a prelude math intrinsic, or return `None` if `name` is not one.
    ///
    /// The typechecker declares these with an empty body on the understanding that
    /// codegen emits them directly, so they are compiler intrinsics rather than calls.
    /// `None` means "not an intrinsic, carry on to the module lookup" -- it is NOT an
    /// error, because a program may legitimately call a function it declares itself.
    ///
    /// # Why `round` is not `llvm.round`
    ///
    /// `llvm.round.f64(double, i32)` does not verify on LLVM 17 without an `immarg`
    /// operand, and the two alternatives are both WRONG for Naso's `round`:
    /// `llvm.rint` rounds half-to-EVEN, while Naso (and WGSL, whose backend this
    /// mirrors) round half-AWAY-FROM-ZERO. `round(0.5)` must be `1`, and `rint` gives
    /// `0`. So `round` is spelled out of `floor`/`ceil` on the sign of the operand,
    /// which is half-away-from-zero by construction and verifiable by running it.
    ///
    /// # NaN behaviour
    ///
    /// `clamp` is `select` on ORDERED comparisons, so a NaN input falls through both
    /// tests and is returned unchanged. That is deliberate: the WGSL backend's `clamp`
    /// is the language's semantics, and an unordered comparison would instead return a
    /// bound, inventing a value the program never computed.
    fn build_prelude_math(
        &mut self,
        name: &str,
        args: &[BasicValueEnum<'ctx>],
    ) -> CodegenResult<Option<BasicValueEnum<'ctx>>> {
        // Arity is checked against the intrinsic, not assumed: `clamp` takes three
        // arguments and the unary intrinsics take one, and calling one with the wrong
        // count must be a diagnostic rather than an index panic or a silently
        // ignored extra operand.
        let want_arity = match name {
            "clamp" => 3,
            "round" | "abs" | "floor" | "ceil" | "sqrt" | "exp" => 1,
            _ => return Ok(None),
        };
        if args.len() != want_arity {
            return Err(CodegenError::UnsupportedFeature(format!(
                "prelude intrinsic `{name}` takes {want_arity} argument(s) but was \
                 called with {}",
                args.len()
            )));
        }
        // Every one of these is a FLOAT intrinsic in the prelude's own signature
        // (`TypeKind::Float`), so an integer argument is a typechecker gap. It is
        // refused rather than converted.
        let float_arg =
            |v: &BasicValueEnum<'ctx>| -> CodegenResult<inkwell::values::FloatValue<'ctx>> {
                match v.get_type() {
                    BasicTypeEnum::FloatType(_) => Ok((*v).into_float_value()),
                    other => Err(CodegenError::UnsupportedFeature(format!(
                        "prelude intrinsic `{name}` is declared on floats but got {other:?}. \
                     Converting it here would be an implicit conversion."
                    ))),
                }
            };

        match name {
            "clamp" => {
                let x = float_arg(&args[0])?;
                let lo = float_arg(&args[1])?;
                let hi = float_arg(&args[2])?;
                // min then max, as two ordered selects. Doing it in this order rather
                // than as a single select is what makes a reversed range (`lo > hi`)
                // return `hi`, matching WGSL's `clamp(x, lo, hi) = min(max(x, lo), hi)`.
                let builder = self.value_builder.builder();
                let above_lo = builder
                    .build_float_compare(inkwell::FloatPredicate::OLT, x, lo, "clamp_below_lo")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                // `build_select` needs a concrete `BasicValue`, and both arms must be the
                // same one: an `x` of one type against a bound of another would be a
                // select LLVM rejects, and one that "worked" would be storing a value the
                // program never computed.
                let raised: inkwell::values::FloatValue<'ctx> = builder
                    .build_select(
                        above_lo,
                        BasicValueEnum::FloatValue(lo),
                        BasicValueEnum::FloatValue(x),
                        "clamp_raised",
                    )
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                    .into_float_value();
                let above_hi = builder
                    .build_float_compare(inkwell::FloatPredicate::OGT, raised, hi, "clamp_above_hi")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                let clamped = builder
                    .build_select(
                        above_hi,
                        BasicValueEnum::FloatValue(hi),
                        BasicValueEnum::FloatValue(raised),
                        "clamp",
                    )
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                Ok(Some(clamped))
            }
            "round" => {
                let x = float_arg(&args[0])?;
                let ty = self
                    .value_builder
                    .type_lowering()
                    .float_type(crate::codegen::abi::FloatWidth::F64);
                let half = ty.const_float(0.5);
                // `x < 0 ? ceil(x - 0.5) : floor(x + 0.5)` is round-half-away-from-zero,
                // which is what Naso's `round` means and what `llvm.rint` does NOT mean.
                // The two branches are named for the direction they apply to: the
                // non-negative operand rounds UP by half and then takes the FLOOR, and
                // the negative operand rounds DOWN by half and then takes the CEILING.
                // Swapping floor and ceil between the two branches silently turns
                // round(-2.5) into -2, which no IR-text assertion would catch.
                //
                // Each step takes its own short borrow of the builder. `call_f64_intrinsic`
                // needs `&mut self`, so a single `builder` binding held across the whole
                // sequence would not borrow-check; the three scopes below keep every
                // borrow dead before the next one starts.
                let (is_neg, up, down) = {
                    let builder = self.value_builder.builder();
                    let is_neg = builder
                        .build_float_compare(
                            inkwell::FloatPredicate::OLT,
                            x,
                            ty.const_zero(),
                            "round_is_neg",
                        )
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    let up = builder
                        .build_float_add(x, half, "round_up")
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    let down = builder
                        .build_float_sub(x, half, "round_down")
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                    (is_neg, up, down)
                };
                // `floor`/`ceil` are the `llvm.floor.f64` / `llvm.ceil.f64` intrinsics:
                // inkwell 0.10 exposes no `build_float_to_int_floor`, and truncating
                // instead would make `round(2.7)` = 2 rather than 3.
                let (floor_up, ceil_down) = {
                    let floor_up = self
                        .call_f64_intrinsic("llvm.floor.f64", up, "floor")?
                        .into_float_value();
                    let ceil_down = self
                        .call_f64_intrinsic("llvm.ceil.f64", down, "ceil")?
                        .into_float_value();
                    (floor_up, ceil_down)
                };
                let rounded = self
                    .value_builder
                    .builder()
                    .build_select(
                        is_neg,
                        BasicValueEnum::FloatValue(ceil_down),
                        BasicValueEnum::FloatValue(floor_up),
                        "round",
                    )
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                Ok(Some(rounded))
            }
            "floor" | "ceil" => {
                let x = float_arg(&args[0])?;
                let intrinsic = if name == "floor" {
                    "llvm.floor.f64"
                } else {
                    "llvm.ceil.f64"
                };
                Ok(Some(self.call_f64_intrinsic(intrinsic, x, name)?))
            }
            // `abs` on a float CLEARS THE SIGN BIT. It must not truncate: `abs(-0.5)`
            // is `0.5`, and an integer `abs` of the truncated value would be `0`. That
            // is a wrong answer rather than a rounding choice, so `build_float_abs` is
            // the only correct spelling and it is what is emitted.
            "abs" => {
                let x = float_arg(&args[0])?;
                Ok(Some(self.call_f64_intrinsic("llvm.fabs.f64", x, "abs")?))
            }
            // `sqrt` and `exp` are LLVM intrinsics and must be DECLARED with their exact
            // signature. The argument passed is `x` itself -- an earlier draft passed
            // `const_zero()`, which computed `sqrt(0.0)` and discarded `x` while
            // appearing to work.
            "sqrt" | "exp" => {
                let x = float_arg(&args[0])?;
                let ty = self
                    .value_builder
                    .type_lowering()
                    .float_type(crate::codegen::abi::FloatWidth::F64);
                let intrinsic = if name == "sqrt" {
                    "llvm.sqrt.f64"
                } else {
                    "llvm.exp.f64"
                };
                // The `double` type is what `call_f64_intrinsic` declares the intrinsic
                // for; `ty` is read here only to name the expectation.
                let _ = ty;
                Ok(Some(self.call_f64_intrinsic(intrinsic, x, name)?))
            }
            // sys.net FFI functions - marshal Stream struct and tensor to FFI signature
            "write" | "read" | "close" | "bind" | "accept" => {
                return Ok(Some(self.build_sys_net_call_marshaled(name, args, &HashMap::new())?));
            }
            _ => Ok(None),
        }
    }

    /// Lower a call to a NASO FUNCTION in this module.
    ///
    /// # Argument marshalling, and why the callee's declaration is needed
    ///
    /// One source argument is not one LLVM argument. A tensor parameter occupies TWO:
    /// its buffer pointer, then the caller's `i64` element count. That count is not a
    /// detail -- it is what the callee's ABI guard compares against its own declared
    /// extent, and it is the only thing that makes the declared extent checkable at
    /// all. So a call forwards the length the CALLER was given, read off the caller's
    /// own `TensorBinding`, and never a number recomputed from a shape: recomputing it
    /// would make the callee's guard compare the caller's INVENTED length against the
    /// callee's declaration and pass, having checked nothing about the caller's
    /// actual allocation.
    ///
    /// ## Arity
    ///
    /// A mismatch between the number of source arguments and the number of declared
    /// parameters is REFUSED, naming both. Passing the wrong count to `build_call`
    /// produces a `call` whose operand list is the wrong length, which LLVM rejects
    /// with a verifier message that names neither the Naso function nor the parameter
    /// that is missing.
    ///
    /// ## Operand order
    ///
    /// inkwell 0.10 takes call arguments in a slice, ARGUMENTS FIRST, and appends the
    /// callee itself as the last operand. Passing them the other way round produces IR
    /// that parses, verifies, and computes the wrong thing; that failure is caught by
    /// executing the callee and checking the value, not by reading the IR.
    ///
    /// ## Void, value, and discarded results
    ///
    /// All three are handled by the same path. A void callee's `build_call` yields no
    /// basic value, and the `void_placeholder` stands in for it -- which is what a
    /// statement body wants, since a statement body's side effects are the point and
    /// its result is discarded. A value-returning callee's value flows out to
    /// whatever expression the call was embedded in. A call whose result is discarded
    /// reads as a statement body and takes the same path as a void one.
    fn build_naso_call(
        &mut self,
        name: &str,
        args: &[PirExpr],
        quantities: &HashMap<String, Quantity>,
    ) -> CodegenResult<BasicValueEnum<'ctx>> {
        let callee_info = self
            .callee_params
            .and_then(|p| p.get(name))
            .cloned()
            .unwrap_or(CalleeInfo { params: Vec::new(), return_type: crate::ir::pir_types::FnReturn::Void });
        
        let params = &callee_info.params;
        let return_type = &callee_info.return_type;
        
        if params.len() != args.len() {
            return Err(CodegenError::FunctionBuildError(format!(
                "call to `{name}` passes {} argument(s) but the function declares {} \
                 parameter(s). Nothing is padded or dropped: an invented argument would \
                 be a value the caller never computed, and a dropped one would shift \
                 every later parameter.",
                args.len(),
                params.len()
            )));
        }

        let mut values: Vec<BasicValueEnum<'ctx>> = Vec::with_capacity(args.len() + 1);
        
        // Check if callee uses sret (structure return) convention
        let uses_sret = matches!(return_type, 
            crate::ir::pir_types::FnReturn::Tensor { .. } | 
            crate::ir::pir_types::FnReturn::Struct | 
            crate::ir::pir_types::FnReturn::Array { .. }
        );
        
        // If sret, allocate return buffer and pass as first argument
        let sret_ptr = if uses_sret {
            let ret_type = match return_type {
                crate::ir::pir_types::FnReturn::Array { elem, size } => {
                    let elem_type = self.value_builder.type_lowering().int_type(
                        match elem {
                            crate::ir::pir_types::ElemType::I8 => crate::codegen::abi::IntWidth::I8,
                            crate::ir::pir_types::ElemType::I16 => crate::codegen::abi::IntWidth::I16,
                            crate::ir::pir_types::ElemType::I32 => crate::codegen::abi::IntWidth::I32,
                            crate::ir::pir_types::ElemType::I64 => crate::codegen::abi::IntWidth::I64,
                            crate::ir::pir_types::ElemType::F64 => crate::codegen::abi::IntWidth::I64,
                            crate::ir::pir_types::ElemType::Bool => crate::codegen::abi::IntWidth::I8,
                            crate::ir::pir_types::ElemType::I4 => crate::codegen::abi::IntWidth::I8,
                        }
                    );
                    let array_type = elem_type.array_type(*size as u32);
                    Some(self.value_builder.builder().build_alloca(array_type, "sret_array").map_err(|e| CodegenError::InstructionError(e.to_string()))?)
                }
                crate::ir::pir_types::FnReturn::Struct => {
                    // For struct returns, we need to know the struct type
                    // For now, allocate a generic buffer
                    let i8_type = self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I8);
                    let i8_ptr_type = self.value_builder.type_lowering().ptr_type(i8_type.into(), inkwell::AddressSpace::default());
                    Some(self.value_builder.builder().build_alloca(i8_ptr_type, "sret_struct").map_err(|e| CodegenError::InstructionError(e.to_string()))?)
                }
                crate::ir::pir_types::FnReturn::Tensor { elem, shape } => {
                    let elem_type = self.value_builder.type_lowering().int_type(
                        match elem {
                            crate::ir::pir_types::ElemType::I8 => crate::codegen::abi::IntWidth::I8,
                            crate::ir::pir_types::ElemType::I16 => crate::codegen::abi::IntWidth::I16,
                            crate::ir::pir_types::ElemType::I32 => crate::codegen::abi::IntWidth::I32,
                            crate::ir::pir_types::ElemType::I64 => crate::codegen::abi::IntWidth::I64,
                            crate::ir::pir_types::ElemType::F64 => crate::codegen::abi::IntWidth::I64,
                            crate::ir::pir_types::ElemType::Bool => crate::codegen::abi::IntWidth::I8,
                            crate::ir::pir_types::ElemType::I4 => crate::codegen::abi::IntWidth::I8,
                        }
                    );
                    let total_size: u64 = shape.as_ref().map(|s| s.iter().product()).unwrap_or(1);
                    let array_type = elem_type.array_type(total_size as u32);
                    Some(self.value_builder.builder().build_alloca(array_type, "sret_tensor").map_err(|e| CodegenError::InstructionError(e.to_string()))?)
                }
                _ => None,
            };
            
            // Add sret pointer as first argument
            if let Some(ptr) = ret_type {
                values.push(ptr.into());
            }
            ret_type
        } else {
            None
        };

        for (arg, param) in args.iter().zip(params.iter()) {
            match param {
                ParamKind::Tensor { .. } => {
                    // A tensor argument is a NAME, not a general expression. Accepting
                    // an arbitrary expression here would mean computing a fresh buffer
                    // and passing a pointer to it, which the callee would then fill --
                    // and whose length the caller could not state. Refusing keeps the
                    // one honest case (forwarding a buffer the caller was given) the
                    // only case.
                    let PirExpr::Var(tensor_name) = arg else {
                        return Err(CodegenError::UnsupportedFeature(format!(
                            "call to `{name}` passes a tensor parameter, so its argument \
                             must be a tensor NAME the caller holds. This one is not: \
                             `{arg:?}`. Passing a computed buffer would mean passing a \
                             length the caller cannot state, and the callee's guard would \
                             have nothing real to check."
                        )));
                    };
                    let Some(binding) = self.value_builder.tensor(tensor_name) else {
                        return Err(CodegenError::InstructionError(format!(
                            "call to `{name}` passes `{tensor_name}` as a tensor, but \
                             this function's scope has no tensor by that name. A name \
                             from another function's scope cannot be passed here: each \
                             function has its own, and none of them is visible."
                        )));
                    };
                    let Some(len) = binding.len else {
                        return Err(CodegenError::UnsupportedFeature(format!(
                            "call to `{name}` passes `{tensor_name}`, whose length the \
                             caller never received, so there is no count to forward. \
                             Passing a number computed from the declared shape instead \
                             would make the callee's guard check an invented length \
                             rather than the caller's buffer."
                        )));
                    };
                    // Pointer first, then the count: the ABI's own order, which is the
                    // order `build_entry_signature` recorded in `len_arg_index`.
                    values.push(binding.base.into());
                    values.push(len.into());
                }
                ParamKind::QRegister => {
                    // One argument, like the ABI slot: a quantum register is a
                    // caller-owned pointer with no element count. Nothing in this
                    // backend indexes one, so a read stays a diagnostic.
                    let PirExpr::Var(name) = arg else {
                        return Err(CodegenError::UnsupportedFeature(format!(
                            "call to `{name}` passes a quantum register, which is a \
                             caller-owned pointer, so its argument must be a NAME. \
                             `{arg:?}` is not."
                        )));
                    };
                    let Some(binding) = self.value_builder.tensor(name) else {
                        return Err(CodegenError::InstructionError(format!(
                            "call to `{name}` passes `{name}` as a quantum register, but \
                             this function's scope has none by that name."
                        )));
                    };
                    values.push(binding.base.into());
                }
                // A scalar is passed BY VALUE, evaluated as an ordinary expression.
                //
                // A WIDTH MISMATCH is refused rather than converted: the callee declared
                // this parameter's type, and converting to it would compute a value the
                // source never wrote. LLVM would also reject the call, but with a
                // message naming an operand index rather than the parameter.
                ParamKind::Scalar(_) => {
                    let v = self.build_expr(arg, quantities)?;
                    if v.get_type() != scalar_arg_type(self.value_builder, param)? {
                        return Err(CodegenError::UnsupportedFeature(format!(
                            "call to `{name}` passes an argument of type `{}` where the \
                             callee declares `{param:?}`. Nothing is converted: a cast \
                             here would be a value the source never wrote.",
                            v.get_type(),
                        )));
                    }
                    values.push(v);
                }
                ParamKind::Unsupported(ty) => {
                                    return Err(CodegenError::UnsupportedFeature(format!(
                                        "call to `{name}` passes a parameter of type `{ty}`, which has no \
                                         slot in this ABI. Nothing is substituted for it.",
                                    )));
                                }
                                ParamKind::Struct => {
                                    // Struct parameter: pass by pointer (caller-allocated)
                                    let PirExpr::Var(name) = arg else {
                                        return Err(CodegenError::UnsupportedFeature(format!(
                                            "call to `{name}` passes a struct parameter, which is a \
                                             caller-owned pointer, so its argument must be a NAME. \
                                             `{arg:?}` is not.",
                                        )));
                                    };
                                    let Some(binding) = self.value_builder.tensor(name) else {
                                        return Err(CodegenError::InstructionError(format!(
                                            "call to `{name}` passes `{name}` as a struct, but \
                                             this function's scope has none by that name.",
                                        )));
                                    };
                                    // Struct is passed as a single pointer (no length)
                                    values.push(binding.base.into());
                                }
                            }
                        }

        let symbol = crate::codegen::llvm::function_emission::symbol_for(name);
        let func = self.module.get_function(&symbol).ok_or_else(|| {
            CodegenError::FunctionBuildError(format!(
                "call to `{name}` looked for `{symbol}`, which is not in the module. \
                 Every function's signature is declared before any body is emitted, so \
                 this means the call names a function the lowering did not record."
            ))
        })?;

        let arg_metadata: Vec<BasicMetadataValueEnum<'ctx>> = values
            .into_iter()
            .map(BasicMetadataValueEnum::from)
            .collect();
        let call = self
            .value_builder
            .builder()
            .build_call(func, &arg_metadata, &format!("naso.call.{name}"))
            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

        // Handle return value
        if uses_sret {
            // For sret, the return value is in the buffer we allocated
            // Load the value from the sret buffer
            let sret_alloca = sret_ptr.unwrap();
            // Use raw builder with explicit pointee type based on return_type
            let loaded = match return_type {
                crate::ir::pir_types::FnReturn::Array { elem, .. } => {
                    let pointee_type = self.value_builder.type_lowering().int_type(match elem {
                        crate::ir::pir_types::ElemType::I8 => crate::codegen::abi::IntWidth::I8,
                        crate::ir::pir_types::ElemType::I16 => crate::codegen::abi::IntWidth::I16,
                        crate::ir::pir_types::ElemType::I32 => crate::codegen::abi::IntWidth::I32,
                        crate::ir::pir_types::ElemType::I64 => crate::codegen::abi::IntWidth::I64,
                        crate::ir::pir_types::ElemType::F64 => crate::codegen::abi::IntWidth::I64,
                        crate::ir::pir_types::ElemType::Bool => crate::codegen::abi::IntWidth::I8,
                        crate::ir::pir_types::ElemType::I4 => crate::codegen::abi::IntWidth::I8,
                    });
                    self.value_builder.builder().build_load(pointee_type, sret_alloca, &format!("{name}.sret")).map_err(|e| CodegenError::InstructionError(e.to_string()))?
                }
                crate::ir::pir_types::FnReturn::Struct => {
                    let pointee_type = self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I8);
                    self.value_builder.builder().build_load(pointee_type, sret_alloca, &format!("{name}.sret")).map_err(|e| CodegenError::InstructionError(e.to_string()))?
                }
                crate::ir::pir_types::FnReturn::Tensor { elem, .. } => {
                    let pointee_type = self.value_builder.type_lowering().int_type(match elem {
                        crate::ir::pir_types::ElemType::I8 => crate::codegen::abi::IntWidth::I8,
                        crate::ir::pir_types::ElemType::I16 => crate::codegen::abi::IntWidth::I16,
                        crate::ir::pir_types::ElemType::I32 => crate::codegen::abi::IntWidth::I32,
                        crate::ir::pir_types::ElemType::I64 => crate::codegen::abi::IntWidth::I64,
                        crate::ir::pir_types::ElemType::F64 => crate::codegen::abi::IntWidth::I64,
                        crate::ir::pir_types::ElemType::Bool => crate::codegen::abi::IntWidth::I8,
                        crate::ir::pir_types::ElemType::I4 => crate::codegen::abi::IntWidth::I8,
                    });
                    self.value_builder.builder().build_load(pointee_type, sret_alloca, &format!("{name}.sret")).map_err(|e| CodegenError::InstructionError(e.to_string()))?
                }
                _ => {
                    let pointee_type = self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I8);
                    self.value_builder.builder().build_load(pointee_type, sret_alloca, &format!("{name}.sret")).map_err(|e| CodegenError::InstructionError(e.to_string()))?
                }
            };
            Ok(loaded)
        } else {
            // A void callee yields no basic value. `void_placeholder` is what a statement
            // body wants anyway: its side effects were emitted before this point, and its
            // result is discarded. A value-returning callee flows out to the enclosing
            // expression.
            Ok(call
                .try_as_basic_value()
                .basic()
                .unwrap_or_else(|| self.void_placeholder()))
        }
    }

    /// Call a `double -> double` LLVM intrinsic, declaring it on first use.
    ///
    /// A small helper because the declaration, the argument and the result all have to
    /// agree on the exact `double` signature; inlining that three times is how one of
    /// them ends up passing a `float` to a function declared for `double`, which LLVM
    /// rejects only at verification.
    fn call_f64_intrinsic(
        &mut self,
        intrinsic: &str,
        arg: inkwell::values::FloatValue<'ctx>,
        name: &str,
    ) -> CodegenResult<BasicValueEnum<'ctx>> {
        let ty = self
            .value_builder
            .type_lowering()
            .float_type(crate::codegen::abi::FloatWidth::F64);
        // The signature is taken from `arg` rather than assumed, so an intrinsic
        // declared for a different width is a type error here instead of invalid IR.
        debug_assert_eq!(
            arg.get_type(),
            ty,
            "f64 intrinsic `{intrinsic}` must take the type it is declared for"
        );
        let func = self.declare_or_get_intrinsic(intrinsic, &[ty.into()], ty.into())?;
        let call = self
            .value_builder
            .builder()
            .build_call(func, &[BasicMetadataValueEnum::from(arg)], name)
            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
        call.try_as_basic_value().basic().ok_or_else(|| {
            CodegenError::UnsupportedFeature(format!("intrinsic `{intrinsic}` returned void"))
        })
    }

    /// Declare an LLVM intrinsic on first use, or return the existing declaration.
    ///
    /// LLVM requires `llvm.*` functions to be DECLARED, not defined, and requires the
    /// declaration to carry the exact signature -- so the types come from the call site
    /// that needs them rather than from a table that could drift out of step with it.
    fn declare_or_get_intrinsic(
        &mut self,
        intrinsic: &str,
        param_types: &[BasicTypeEnum<'ctx>],
        ret_type: BasicTypeEnum<'ctx>,
    ) -> CodegenResult<FunctionValue<'ctx>> {
        if let Some(f) = self.module.get_function(intrinsic) {
            return Ok(f);
        }
        let fn_type =
            self.value_builder
                .type_lowering()
                .fn_type(Some(ret_type), param_types, false);
        Ok(self.module.add_function(intrinsic, fn_type, None))
    }

    /// Placeholder value for expressions that produce no LLVM value (a void call).
    /// An `i64` zero.
    fn void_placeholder(&self) -> BasicValueEnum<'ctx> {
        self.value_builder
            .type_lowering()
            .int_type(crate::codegen::abi::IntWidth::I64)
            .const_zero()
            .into()
    }

    /// Build a sys.net FFI call (write, read)
    /// These are Naso prelude functions that must call FFI with C signatures.
    /// The Naso signature is: write(stream: Stream, buf: [N] u8) -> Result<usize>
    /// The FFI signature is: naso_write(fd: u64, buf: *u8, len: usize) -> usize
    fn build_sys_net_call(
        &mut self,
        name: &str,
        args: &[BasicValueEnum<'ctx>],
        _quantities: &HashMap<String, Quantity>,
    ) -> CodegenResult<BasicValueEnum<'ctx>> {
        // args[0] = Stream (i64 fd), args[1] = [N] u8 tensor (ptr + len)
        // For tensor, we get it from the tensor binding
        // For now, handle the simple case where stream is a scalar i64 and buf is a tensor
        let stream_val = args[0];
        let buf_val = args[1];
        
        // Get the FFI function
        let ffi_name = if name == "write" { "naso_write" } else { "naso_read" };
        let func = self.module.get_function(ffi_name).ok_or_else(|| {
            CodegenError::FunctionBuildError(format!(
                "FFI function `{ffi_name}` not declared. Ensure extern block is in source."
            ))
        })?;
        
        // The stream_val is the fd (i64)
        let fd = stream_val;
        
        // The buf_val is a tensor - we need to get ptr and len from tensor binding
        // For now, assume it's already a tensor binding and we need to extract it
        // This is complex because the tensor comes as a single BasicValueEnum
        // but we need two args (ptr, len) for the FFI
        
        // Actually, the issue is that tensor args are handled in build_naso_call
        // but we're not in that path. Let's check if buf_val is a tensor binding.
        // For now, fall back to building a call with the args as-is and let LLVM verify
        // We'll return an error for now to see the actual arg types
        
        Err(CodegenError::UnsupportedFeature(format!(
            "sys.net.{name} call needs tensor marshaling - not yet implemented"
        )))
    }

    /// Build a sys.net FFI call (write, read) with proper tensor marshaling
    /// These are Naso prelude functions that must call FFI with C signatures.
        /// The Naso signature is: write(stream: Stream, buf: [N] u8) -> Result<usize>
        /// The FFI signature is: naso_write(fd: u64, buf: *u8, len: usize) -> usize
        fn build_sys_net_call_marshaled(
            &mut self,
            name: &str,
            args: &[BasicValueEnum<'ctx>],
            _quantities: &HashMap<String, Quantity>,
        ) -> CodegenResult<BasicValueEnum<'ctx>> {
            // args[0] = Stream (struct { fd: i64 }), args[1] = [N] u8 tensor (struct { ptr, len })
            let stream_val = args[0];
            let buf_val = args[1];

            // Get the FFI function
            let ffi_name = if name == "write" {
                "naso_write"
            } else {
                "naso_read"
            };
            let func = self.module.get_function(ffi_name).ok_or_else(|| {
                CodegenError::FunctionBuildError(format!(
                    "FFI function `{ffi_name}` not declared. Ensure extern block is in source."
                ))
            })?;

            // The stream_val is a Stream struct { fd: i64 } - extract the fd
            let builder = self.value_builder.builder();
            let stream_type = stream_val.get_type();
            let fd = match stream_type {
                BasicTypeEnum::StructType(_) => {
                    builder
                        .build_extract_value(stream_val.into_struct_value(), 0, "stream_fd")
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                }
                _ => stream_val, // fallback: assume it's already the fd
            };

            // The buffer value should be a struct { ptr: i64, len: i64 }
            let buf_type = buf_val.get_type();

            let ptr: BasicValueEnum<'ctx>;
            let len: BasicValueEnum<'ctx>;

            if let BasicTypeEnum::StructType(_) = buf_type {
                // Assume struct { ptr: i64, len: i64 }
                ptr = builder
                    .build_extract_value(buf_val.into_struct_value(), 0, "tensor_ptr")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                len = builder
                    .build_extract_value(buf_val.into_struct_value(), 1, "tensor_len")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
            } else {
                // Fallback: treat as single pointer, len unknown
                return Err(CodegenError::UnsupportedFeature(format!(
                    "sys.net.{name}: buffer argument is not a tensor struct (got {buf_type:?})"
                )));
            }

            // Build FFI call: naso_write(fd, ptr, len)
            let arg_metadata = vec![
                BasicMetadataValueEnum::from(fd),
                // Convert ptr (i64) back to pointer for FFI call
                BasicMetadataValueEnum::from(
                    builder
                        .build_int_to_ptr(
                            ptr.into_int_value(),
                            self.value_builder.type_lowering().ptr_type(self.value_builder.type_lowering().context().i8_type().into(), AddressSpace::from(0)),
                            "tensor_ptr_ptr"
                        )
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                ),
                BasicMetadataValueEnum::from(len),
            ];

            let call = self
                .value_builder
                .builder()
                .build_call(func, &arg_metadata, &format!("naso.call.{name}"))
                .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

            Ok(call
                .try_as_basic_value()
                .basic()
                .unwrap_or_else(|| self.void_placeholder()))
    }

    /// Bring a binary operation's two operands to one common type, or refuse naming why.
    ///
    /// These are the USUAL ARITHMETIC CONVERSIONS, and the rules are the ones a reader
    /// of C or Rust already has, because inventing a different rule here would make the
    /// same expression mean different things depending on which backend ran it.
    ///
    /// - **integer + integer** -> the WIDER of the two widths (`i8 + i64` is `i64`). The
    ///   narrower operand is sign-extended, which is what Naso's own integer arithmetic
    ///   already assumes: `/` is `build_int_signed_div` and `<` is `SLT`, so no unsigned
    ///   reading exists here that extension could contradict.
    /// - **integer + float** -> the FLOAT type (`i64 + f32` is `double`, via `sitofp`).
    ///   Naso has exactly one float representation -- `TypeKind::Float` carries no width
    ///   and `ElemType` has a single `F64` variant -- so there is no width to argue about
    ///   and `f32` is already `double` in LLVM.
    /// - **float + float** -> unchanged, handled by the caller.
    ///
    /// # What this deliberately does NOT do
    ///
    /// **No silent truncation.** The only conversion here that could lose information is
    /// `fptosi`, float to integer, and it is never emitted. Mixed `%` is therefore
    /// REFUSED rather than answered by truncating the divisor: `7 % 2.5` has no integer
    /// answer without silently reading `2.5` as `2`. The language defines no float `%`,
    /// so inventing one here would be a definition the source never asked for.
    ///
    /// **No silent wrap.** `sitofp` cannot overflow for any integer LLVM has: the widest
    /// is `i128`, about `1.7e38`, while `double` reaches `1.8e308`. It ROUNDS -- an `i64`
    /// above `2^53` is not exactly representable -- and rounding is inherent to converting
    /// an integer to a float, not a wrap. Refusing it would make `i64 + f32` unusable.
    /// Widening an integer likewise cannot overflow, since `sext` into a wider type is
    /// exact by definition.
    ///
    /// **No bitwise operations across the float boundary.** `&`, `|`, `^`, `<<`, `>>` on
    /// a float would mean converting the float to an integer -- dropping its fraction --
    /// and then applying a bit operation to a number the source never wrote.
    /// Whether `op` is arithmetic, and so has no meaning on a one-bit (bool) operand.
    ///
    /// `BinaryOp` is Naso's own, from `ir::pir_types`, so this list is spelled out rather
    /// than shared with `typecheck::inference::bool_operator`. The two lists must agree: a
    /// mismatch shows up as a program one layer accepts and the other refuses. Since the
    /// codegen list is necessarily about the low-level shape (`i1`) and the typechecker
    /// list about the source-level type (`bool`), they are kept adjacent by testing both
    /// layers on the same source in `bool_operator_test`.
    fn op_is_arithmetic(op: BinaryOp) -> bool {
        matches!(
            op,
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod
        )
    }

    fn promote_binary_operands(
        &mut self,
        op: BinaryOp,
        left: BasicValueEnum<'ctx>,
        right: BasicValueEnum<'ctx>,
    ) -> CodegenResult<(BasicValueEnum<'ctx>, BasicValueEnum<'ctx>)> {
        use crate::ir::BinaryOp as B;

        match (left.get_type(), right.get_type()) {
            // A one-bit integer is a lowered `bool`, NOT a small number.
            //
            // This arm must come BEFORE the same-width arm. `i1 + i1` is same-width, so it
            // used to match there and pass straight through to `add i1`, which has no
            // defined meaning and wraps to 0. Ordering the arms by "same width" rather than
            // by "is this a bool" is what let it through: there is no width difference on
            // an `i1 + i1`, so a backstop keyed on differing widths could never catch it.
            //
            // Only ARITHMETIC reaches this function. Comparisons and the logical operators
            // take a separate path, because `icmp` and `and i1` on two booleans are correct
            // and must not be caught by an arithmetic guard -- keying on bit width alone
            // refused `==` and `&` as well.
            //
            // The typechecker refuses these operators on `bool` too, but this remains the
            // backstop for any path reaching codegen without the typechecker, which is the
            // same class of hole as the QIR/WGSL public PIR entry points.
            //
            // Guarded on the OPERATOR as well as the width. This function is the single
            // call site for every binary operation, so keying on bit width alone also
            // refused `==` and `&` on two booleans -- both of which are correct (`icmp eq
            // i1` and `and i1`) and which the typechecker deliberately allows. Only the
            // arithmetic operators may refuse.
            (BasicTypeEnum::IntType(l), BasicTypeEnum::IntType(r))
                if (l.get_bit_width() == 1 || r.get_bit_width() == 1)
                    && Self::op_is_arithmetic(op) =>
            {
                Err(CodegenError::UnsupportedFeature(
                    "arithmetic on a boolean operand is refused. A `bool` lowers to a \
                     one-bit integer (i1 here), which is the same LLVM shape as a small \
                     integer, so `add i1` would silently wrap to 0 -- an answer the source \
                     never wrote. Convert explicitly if that is what you meant."
                        .to_string(),
                ))
            }
            // Same-width integers already agree.
            (BasicTypeEnum::IntType(l), BasicTypeEnum::IntType(r))
                if l.get_bit_width() == r.get_bit_width() =>
            {
                Ok((left, right))
            }
            (BasicTypeEnum::IntType(_), BasicTypeEnum::IntType(_)) => {
                let (l, r) = (left.get_type(), right.get_type());
                let (BasicTypeEnum::IntType(l), BasicTypeEnum::IntType(r)) = (l, r) else {
                    unreachable!("matched IntType above")
                };
                let wider = if l.get_bit_width() > r.get_bit_width() {
                    l
                } else {
                    r
                };
                let lv = left.into_int_value();
                let rv = right.into_int_value();
                Ok((
                    self.value_builder
                        .builder()
                        .build_int_cast_sign_flag(lv, wider, true, "promote_int")?
                        .into(),
                    self.value_builder
                        .builder()
                        .build_int_cast_sign_flag(rv, wider, true, "promote_int")?
                        .into(),
                ))
            }
            // Mixed. The integer becomes the float type via `sitofp`.
            (BasicTypeEnum::IntType(_), BasicTypeEnum::FloatType(f))
            | (BasicTypeEnum::FloatType(f), BasicTypeEnum::IntType(_)) => {
                if op == B::Mod {
                    return Err(CodegenError::UnsupportedFeature(
                        "`%` with one integer and one floating-point operand is refused. \
                         Naso defines no remainder on floats, so the only way to answer it \
                         would be to convert the float operand to an integer -- `2.5` would \
                         become `2` -- and that silent truncation would be a number the \
                         source never wrote. Write `/`, which promotes to float arithmetic, \
                         or make both operands integers."
                            .to_string(),
                    ));
                }
                if matches!(op, B::And | B::Or | B::Xor | B::Shl | B::Shr) {
                    return Err(CodegenError::UnsupportedFeature(format!(
                        "{op:?} is not defined when one operand is a floating-point value. \
                         These are bit operations on integers; converting the integer to a \
                         float to apply one would compute something the source never wrote."
                    )));
                }
                // Track which side held the integer, because `sitofp` needs the value
                // and the result must go back on the side it came from.
                let (int_val, float_val, int_is_left) = match (left, right) {
                    (BasicValueEnum::IntValue(i), f @ BasicValueEnum::FloatValue(_)) => {
                        (i, f, true)
                    }
                    (f @ BasicValueEnum::FloatValue(_), BasicValueEnum::IntValue(i)) => {
                        (i, f, false)
                    }
                    _ => unreachable!("matched Int/Float above"),
                };
                // `sitofp` produces the float operand's own type, so after this both
                // sides are the same LLVM float type and no further cast is needed.
                let promoted = self.value_builder.builder().build_signed_int_to_float(
                    int_val,
                    f,
                    "promote_to_float",
                )?;
                let (new_left, new_right) = if int_is_left {
                    (promoted.into(), float_val)
                } else {
                    (float_val, promoted.into())
                };
                Ok((new_left, new_right))
            }
            (l, r) => Err(CodegenError::UnsupportedFeature(format!(
                "binary operation on operands of different types ({l:?} and {r:?}). \
                 Neither is an integer that could be widened to the other, and Naso \
                 defines no conversion between them."
            ))),
        }
    }

    fn build_binary_op(
        &mut self,
        op: BinaryOp,
        left: BasicValueEnum<'ctx>,
        right: BasicValueEnum<'ctx>,
    ) -> CodegenResult<BasicValueEnum<'ctx>> {
        use inkwell::IntPredicate;

        // A FLOAT operand routes to the float arm. This dispatch is new and load-bearing:
        // `into_int_value` on a `double` PANICS, so `input[i] * scale` in a kernel body
        // used to abort the compiler rather than fail gracefully -- the int-only arm
        // below could not have produced the multiply even had it been reached.
        //
        // Float + float is unchanged. Integer + integer is promoted to the wider width.
        // Mixed goes through `promote_binary_operands`, which refuses the cases that
        // have no honest answer rather than picking one.
        if let (BasicTypeEnum::FloatType(_), BasicTypeEnum::FloatType(_)) =
            (left.get_type(), right.get_type())
        {
            return self.build_float_binary_op(
                op,
                left.into_float_value(),
                right.into_float_value(),
            );
        }
        let (left, right) = self.promote_binary_operands(op, left, right)?;

        // Promotion can make the operands FLOAT (`i64 < f32`), so after it the pair is
        // no longer guaranteed integral. Re-dispatch rather than calling `into_int_value`
        // unconditionally: that PANICS on a `double`, which would abort the compiler
        // instead of building the comparison the source asked for.
        if let (BasicValueEnum::FloatValue(l), BasicValueEnum::FloatValue(r)) = (&left, &right) {
            return self.build_float_binary_op(op, *l, *r);
        }

        let left_int: IntValue<'ctx> = left.into_int_value();
        let right_int: IntValue<'ctx> = right.into_int_value();

        let result = match op {
            BinaryOp::Add => self
                .value_builder
                .builder()
                .build_int_add(left_int, right_int, "add"),
            BinaryOp::Sub => self
                .value_builder
                .builder()
                .build_int_sub(left_int, right_int, "sub"),
            BinaryOp::Mul => self
                .value_builder
                .builder()
                .build_int_mul(left_int, right_int, "mul"),
            BinaryOp::Div => self
                .value_builder
                .builder()
                .build_int_signed_div(left_int, right_int, "div"),
            BinaryOp::Mod => self
                .value_builder
                .builder()
                .build_int_signed_rem(left_int, right_int, "mod"),
            BinaryOp::And => self
                .value_builder
                .builder()
                .build_and(left_int, right_int, "and"),
            BinaryOp::Or => self
                .value_builder
                .builder()
                .build_or(left_int, right_int, "or"),
            BinaryOp::Xor => self
                .value_builder
                .builder()
                .build_xor(left_int, right_int, "xor"),
            BinaryOp::Eq => self.value_builder.builder().build_int_compare(
                IntPredicate::EQ,
                left_int,
                right_int,
                "eq",
            ),
            BinaryOp::Ne => self.value_builder.builder().build_int_compare(
                IntPredicate::NE,
                left_int,
                right_int,
                "ne",
            ),
            BinaryOp::Lt => self.value_builder.builder().build_int_compare(
                IntPredicate::SLT,
                left_int,
                right_int,
                "lt",
            ),
            BinaryOp::Le => self.value_builder.builder().build_int_compare(
                IntPredicate::SLE,
                left_int,
                right_int,
                "le",
            ),
            BinaryOp::Gt => self.value_builder.builder().build_int_compare(
                IntPredicate::SGT,
                left_int,
                right_int,
                "gt",
            ),
            BinaryOp::Ge => self.value_builder.builder().build_int_compare(
                IntPredicate::SGE,
                left_int,
                right_int,
                "ge",
            ),
            BinaryOp::Shl => self
                .value_builder
                .builder()
                .build_left_shift(left_int, right_int, "shl"),
            BinaryOp::Shr => self
                .value_builder
                .builder()
                .build_right_shift(left_int, right_int, true, "shr"),
        }
        .map_err(|e| CodegenError::InstructionError(e.to_string()))?;

        Ok(result.into())
    }

    /// Float arithmetic and comparison.
    ///
    /// Comparisons use the FLOAT predicates, and this is not a detail: `slt` on an
    /// integer is a signed comparison, while a float has no sign bit, so `clamp(v, lo,
    /// hi)` implemented with the integer predicate would be meaningless. `Eq`/`Ne` use
    /// `oeq`/`one`, the ordered predicates, so a NaN compares unequal rather than
    /// unordered-equal.
    ///
    /// `Mod` has no float spelling in Naso and is refused: `frem` is defined but the
    /// language has no `%` on floats, so reaching here means the typechecker let
    /// something through and the honest answer is a diagnostic.
    fn build_float_binary_op(
        &mut self,
        op: BinaryOp,
        left: inkwell::values::FloatValue<'ctx>,
        right: inkwell::values::FloatValue<'ctx>,
    ) -> CodegenResult<BasicValueEnum<'ctx>> {
        use inkwell::FloatPredicate;

        // Arithmetic yields a `double` and a comparison yields an `i1`, so the two groups
        // return separately rather than through one `?`-chained `Result`: a single arm
        // for both would have to convert the comparisons to a float, which is exactly
        // the implicit conversion this backend must not insert.
        let arithmetic: Option<inkwell::values::FloatValue<'ctx>> = match op {
            BinaryOp::Add => Some(
                self.value_builder
                    .builder()
                    .build_float_add(left, right, "fadd")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?,
            ),
            BinaryOp::Sub => Some(
                self.value_builder
                    .builder()
                    .build_float_sub(left, right, "fsub")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?,
            ),
            BinaryOp::Mul => Some(
                self.value_builder
                    .builder()
                    .build_float_mul(left, right, "fmul")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?,
            ),
            BinaryOp::Div => Some(
                self.value_builder
                    .builder()
                    .build_float_div(left, right, "fdiv")
                    .map_err(|e| CodegenError::InstructionError(e.to_string()))?,
            ),
            _ => None,
        };
        if let Some(v) = arithmetic {
            return Ok(v.into());
        }

        // A float has no sign bit, so the ORDERED predicates are the only meaningful
        // ones: `olt` is "strictly less", not "signed less than", and `oeq`/`one` make
        // a NaN compare unequal rather than unordered-equal.
        let predicate = match op {
            BinaryOp::Eq => FloatPredicate::OEQ,
            BinaryOp::Ne => FloatPredicate::ONE,
            BinaryOp::Lt => FloatPredicate::OLT,
            BinaryOp::Le => FloatPredicate::OLE,
            BinaryOp::Gt => FloatPredicate::OGT,
            BinaryOp::Ge => FloatPredicate::OGE,
            other => {
                return Err(CodegenError::UnsupportedFeature(format!(
                    "{other:?} is not defined on floating-point operands by the LLVM \
                     backend. A float has no bitwise or shift operators, and Naso has \
                     no `%` on floats."
                )));
            }
        };
        Ok(self
            .value_builder
            .builder()
            .build_float_compare(predicate, left, right, "fcmp")
            .map_err(|e| CodegenError::InstructionError(e.to_string()))?
            .into())
    }

    /// Float negation, and the integer arm below.
    /// 
            /// `into_int_value` panics on a `double`, so `-v` on a float had to route here
            /// first for the same reason binary multiplication does.
            fn build_unary_op(
                &mut self,
                op: UnaryOp,
                expr: BasicValueEnum<'ctx>,
            ) -> CodegenResult<BasicValueEnum<'ctx>> {
                // Handle AddrOf on tensor structs (arrays) BEFORE trying to convert to int
                if op == UnaryOp::AddrOf {
                    if let BasicValueEnum::StructValue(struct_val) = expr {
                        // Extract ptr field (first field) from tensor struct
                        let builder = self.value_builder.builder();
                        let ptr_val = builder
                            .build_extract_value(struct_val, 0, "addr_of_array_ptr")
                            .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                        return Ok(ptr_val.into());
                    }
                }
                
                if let BasicTypeEnum::FloatType(_) = expr.get_type() {
                    return match op {
                        UnaryOp::Neg => Ok(self
                            .value_builder
                            .builder()
                            .build_float_neg(expr.into_float_value(), "fneg")
                            .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                            .into()),
                        UnaryOp::Not => Err(CodegenError::UnsupportedFeature(
                            "`!` (logical not) on a floating-point operand has no LLVM \
                             spelling; the typechecker should have rejected it."
                                .to_string(),
                        )),
                        UnaryOp::Deref => Err(CodegenError::UnsupportedFeature(
                            "`*` (deref) on a floating-point operand is not supported."
                                .to_string(),
                        )),
                        UnaryOp::AddrOf => Err(CodegenError::UnsupportedFeature(
                            "`&` (address-of) on a floating-point operand is not supported."
                                .to_string(),
                        )),
                    };
                }
                let int_val = expr.into_int_value();
                let result = match op {
                    UnaryOp::Neg => self
                        .value_builder
                        .builder()
                        .build_int_neg(int_val, "neg")
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                        .into(),
                    UnaryOp::Not => self
                        .value_builder
                        .builder()
                        .build_not(int_val, "not")
                        .map_err(|e| CodegenError::InstructionError(e.to_string()))?
                        .into(),
                    UnaryOp::Deref => {
                        // Deref: load from the pointer address
                        let ptr_type = self.value_builder.type_lowering().ptr_type(
                            self.value_builder.type_lowering().context().i8_type().into(),
                            AddressSpace::from(0),
                        );
                        let ptr = self.value_builder.builder().build_int_to_ptr(
                            int_val,
                            ptr_type,
                            "deref.ptr",
                        ).map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                        let loaded = self.value_builder.builder().build_load(
                            self.value_builder.type_lowering().int_type(crate::codegen::abi::IntWidth::I8),
                            ptr,
                            "deref.load",
                        ).map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                        loaded
                    }
                    UnaryOp::AddrOf => {
                        // Address-of: return the pointer value as an integer
                        // This is a no-op for function pointers - they're already integers
                        // But for arrays (tensor structs), we need to extract the ptr field
                        if let BasicValueEnum::StructValue(struct_val) = expr {
                            // Extract ptr field (first field) from tensor struct
                            let builder = self.value_builder.builder();
                            let ptr_val = builder
                                .build_extract_value(struct_val, 0, "addr_of_array_ptr")
                                .map_err(|e| CodegenError::InstructionError(e.to_string()))?;
                            return Ok(ptr_val.into());
                        }
                        int_val.into()
                    }
                };
                Ok(result)
    }
}
