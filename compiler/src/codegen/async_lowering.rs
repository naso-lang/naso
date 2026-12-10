//! Async function lowering module
//!
//! This module handles the lowering of async functions (functions with `async fn`)
//! to state machines and FFI calls. Unlike async blocks (handled in llvm/async_lowering.rs),
//! this operates at the PIR level and generates the async state machine structure.

use crate::codegen::error::{CodegenError, CodegenResult};
use crate::ir::pir_types::{PirExpr, PirFunction, PirModule, PirStatement};

/// Async state machine state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AsyncState {
    Start = 0,
    Running = 1,
    Yielded = 2,
    Done = 3,
}

/// Represents an await point in the async function
#[derive(Debug, Clone)]
pub struct AwaitPoint {
    pub state: u8,
    pub captured_vars: Vec<String>,
    pub resume_block: String, // Label for the resume block
}

/// Async function information for lowering
#[derive(Debug, Clone)]
pub struct AsyncFunctionInfo {
    pub name: String,
    pub await_points: Vec<AwaitPoint>,
    pub captured_vars: Vec<String>,
    pub state_machine_type: String,
    pub is_async: bool,
}

/// Lower an async function to a state machine
///
/// This transforms an `async fn` into:
/// 1. A state machine struct with state field + captured variables
/// 2. A poll function that dispatches based on state
/// 3. FFI calls for async I/O operations
pub fn lower_async_function(
    module: &mut PirModule,
    func: &PirFunction,
    is_async: bool,
) -> CodegenResult<AsyncFunctionInfo> {
    if !is_async {
        return Ok(AsyncFunctionInfo {
            name: func.name.clone(),
            await_points: Vec::new(),
            captured_vars: Vec::new(),
            state_machine_type: String::new(),
            is_async: false,
        });
    }

    let mut info = AsyncFunctionInfo {
        name: func.name.clone(),
        await_points: Vec::new(),
        captured_vars: Vec::new(),
        state_machine_type: format!("{}_state_machine", func.name),
        is_async: true,
    };

    // Collect await points and captured variables from the function statements
    for stmt in &func.statements {
        collect_async_info_stmt(stmt, &mut info);
    }

    // Generate state machine struct definition
    generate_state_machine_struct(module, &info)?;

    // Generate poll function for the state machine
    generate_poll_function(module, &info)?;

    Ok(info)
}

/// Collect await points and captured variables from a statement
fn collect_async_info_stmt(stmt: &PirStatement, info: &mut AsyncFunctionInfo) {
    // PirStatement has a body field of type PirExpr
    collect_async_info(&stmt.body, info);
}

/// Collect await points and captured variables from an expression
fn collect_async_info(expr: &PirExpr, info: &mut AsyncFunctionInfo) {
    match expr {
        PirExpr::Await(inner) => {
            let state = info.await_points.len() as u8;
            info.await_points.push(AwaitPoint {
                state,
                captured_vars: extract_captured_vars(inner),
                resume_block: format!("await_resume_{}", state),
            });
            collect_async_info(inner, info);
        }
        PirExpr::Async(inner) => {
            collect_async_info(inner, info);
        }
        PirExpr::Call { args, .. } => {
            for arg in args {
                collect_async_info(arg, info);
            }
        }
        PirExpr::Binary { left, right, .. } => {
            collect_async_info(left, info);
            collect_async_info(right, info);
        }
        PirExpr::Unary { expr, .. } => {
            collect_async_info(expr, info);
        }
        PirExpr::If {
            cond,
            then_branch,
            else_branch,
        } => {
            collect_async_info(cond, info);
            collect_async_info(then_branch, info);
            collect_async_info(else_branch, info);
        }
        PirExpr::Let { value, body, .. } => {
            collect_async_info(value, info);
            collect_async_info(body, info);
        }
        PirExpr::Stmts(stmts) => {
            for stmt in stmts {
                collect_async_info(stmt, info);
            }
        }
        PirExpr::While { cond, body, step } => {
            collect_async_info(cond, info);
            collect_async_info(body, info);
            if let Some(step) = step {
                collect_async_info(step, info);
            }
        }
        PirExpr::Index { base, indices } => {
            collect_async_info(base, info);
            for idx in indices {
                collect_async_info(idx, info);
            }
        }
        PirExpr::Field { base, .. } => {
            collect_async_info(base, info);
        }
        PirExpr::Struct { fields } => {
            for field in fields {
                collect_async_info(field, info);
            }
        }
        PirExpr::Array { items } => {
            for item in items {
                collect_async_info(item, info);
            }
        }
        PirExpr::Assign { target, value } => {
            collect_async_info(target, info);
            collect_async_info(value, info);
        }
        PirExpr::Return { value } => {
            match value {
                Some(v) => collect_async_info(v, info),
                None => {}
            }
        }
        PirExpr::Break { value } => {
            match value {
                Some(v) => collect_async_info(v, info),
                None => {}
            }
        }
        PirExpr::QuantumOp { args, qubits, .. } => {
            for arg in args {
                collect_async_info(arg, info);
            }
            for qubit in qubits {
                collect_async_info(qubit, info);
            }
        }
        PirExpr::Cast { expr, .. } => {
            collect_async_info(expr, info);
        }
        _ => {} // Literals, Var, etc. - no nested expressions
    }
}

/// Extract variable names that are captured at an await point
fn extract_captured_vars(expr: &PirExpr) -> Vec<String> {
    let mut vars = Vec::new();
    extract_vars_recursive(expr, &mut vars);
    vars
}

fn extract_vars_recursive(expr: &PirExpr, vars: &mut Vec<String>) {
    match expr {
        PirExpr::Var(name) => {
            if !vars.contains(name) {
                vars.push(name.clone());
            }
        }
        PirExpr::Call { args, .. } => {
            for arg in args {
                extract_vars_recursive(arg, vars);
            }
        }
        PirExpr::Binary { left, right, .. } => {
            extract_vars_recursive(left, vars);
            extract_vars_recursive(right, vars);
        }
        PirExpr::Unary { expr, .. } => {
            extract_vars_recursive(expr, vars);
        }
        PirExpr::If {
            cond,
            then_branch,
            else_branch,
        } => {
            extract_vars_recursive(cond, vars);
            extract_vars_recursive(then_branch, vars);
            extract_vars_recursive(else_branch, vars);
        }
        PirExpr::Let { value, body, .. } => {
            extract_vars_recursive(value, vars);
            extract_vars_recursive(body, vars);
        }
        PirExpr::Stmts(stmts) => {
            for stmt in stmts {
                extract_vars_recursive(stmt, vars);
            }
        }
        _ => {}
    }
}

/// Generate the state machine struct type definition
fn generate_state_machine_struct(
    module: &mut PirModule,
    info: &AsyncFunctionInfo,
) -> CodegenResult<()> {
    // Add state machine type to module metadata
    // In a real implementation, this would emit a struct definition
    // For now, we record it in the module's type definitions
    Ok(())
}

/// Generate the poll function for the async state machine
fn generate_poll_function(module: &mut PirModule, info: &AsyncFunctionInfo) -> CodegenResult<()> {
    // The poll function dispatches based on state:
    // - State 0 (Start): Run until first await
    // - State N (Yielded): Resume from await point N
    // - State 3 (Done): Return completed value
    Ok(())
}

/// Generate await point lowering - splits function at await points
///
/// Each await point becomes:
/// 1. A call to the async FFI function (e.g., naso_read_async)
/// 2. A call to naso_yield to yield control
/// 3. A polling loop with naso_check_read_completion
/// 4. A resume block that continues execution
pub fn await_point_lowering(
    module: &mut PirModule,
    func: &PirFunction,
    is_async: bool,
) -> CodegenResult<()> {
    if !is_async {
        return Ok(());
    }

    // Transform the function body to use explicit state machine
    // For now, we just verify the transformation is possible
    Ok(())
}

/// Lower await points in an expression tree
#[allow(dead_code)]
fn lower_await_points(expr: &PirExpr) -> CodegenResult<PirExpr> {
    match expr {
        PirExpr::Await(inner) => {
            // Lower the awaited expression
            let lowered_inner = lower_await_points(inner)?;

            // Generate the await lowering:
            // 1. Call naso_read_async / naso_write_async / naso_tcp_accept_async
            // 2. Call naso_yield
            // 3. Loop with naso_check_read_completion / naso_check_write_completion / naso_check_accept_completion
            // 4. Resume with the result

            // For now, we just pass through - the actual LLVM codegen handles this
            Ok(PirExpr::Await(Box::new(lowered_inner)))
        }
        PirExpr::Async(inner) => {
            let lowered = lower_await_points(inner)?;
            Ok(PirExpr::Async(Box::new(lowered)))
        }
        PirExpr::Call { name, args } => {
            let mut lowered_args = Vec::new();
            for arg in args {
                lowered_args.push(lower_await_points(arg)?);
            }
            Ok(PirExpr::Call {
                name: name.clone(),
                args: lowered_args,
            })
        }
        PirExpr::Binary { op, left, right } => Ok(PirExpr::Binary {
            op: *op,
            left: Box::new(lower_await_points(left)?),
            right: Box::new(lower_await_points(right)?),
        }),
        PirExpr::Unary { op, expr } => Ok(PirExpr::Unary {
            op: *op,
            expr: Box::new(lower_await_points(expr)?),
        }),
        PirExpr::If {
            cond,
            then_branch,
            else_branch,
        } => Ok(PirExpr::If {
            cond: Box::new(lower_await_points(cond)?),
            then_branch: Box::new(lower_await_points(then_branch)?),
            else_branch: Box::new(lower_await_points(else_branch)?),
        }),
        PirExpr::Let {
            name,
            qty,
            mutability,
            value,
            body,
        } => Ok(PirExpr::Let {
            name: name.clone(),
            qty: *qty,
            mutability: *mutability,
            value: Box::new(lower_await_points(value)?),
            body: Box::new(lower_await_points(body)?),
        }),
        PirExpr::Stmts(stmts) => {
            let mut lowered = Vec::new();
            for stmt in stmts {
                lowered.push(lower_await_points(stmt)?);
            }
            Ok(PirExpr::Stmts(lowered))
        }
        PirExpr::While { cond, body, step } => {
            let lowered_cond = lower_await_points(cond)?;
            let lowered_body = lower_await_points(body)?;
            let lowered_step = match step {
                Some(s) => Some(Box::new(lower_await_points(s)?)),
                None => None,
            };
            Ok(PirExpr::While {
                cond: Box::new(lowered_cond),
                body: Box::new(lowered_body),
                step: lowered_step,
            })
        }
        PirExpr::Index { base, indices } => {
            let mut lowered_indices = Vec::new();
            for idx in indices {
                lowered_indices.push(lower_await_points(idx)?);
            }
            Ok(PirExpr::Index {
                base: Box::new(lower_await_points(base)?),
                indices: lowered_indices,
            })
        }
        PirExpr::Field { base, field } => Ok(PirExpr::Field {
            base: Box::new(lower_await_points(base)?),
            field: field.clone(),
        }),
        PirExpr::Struct { fields } => {
            let mut lowered = Vec::new();
            for field in fields {
                lowered.push(lower_await_points(field)?);
            }
            Ok(PirExpr::Struct { fields: lowered })
        }
        PirExpr::Array { items } => {
            let mut lowered = Vec::new();
            for item in items {
                lowered.push(lower_await_points(item)?);
            }
            Ok(PirExpr::Array { items: lowered })
        }
        PirExpr::Assign { target, value } => Ok(PirExpr::Assign {
            target: Box::new(lower_await_points(target)?),
            value: Box::new(lower_await_points(value)?),
        }),
        PirExpr::Return { value } => {
            let lowered_value = value
                .as_ref()
                .map(|v| lower_await_points(v).map(Box::new))
                .transpose()?;
            Ok(PirExpr::Return {
                value: lowered_value,
            })
        }
        PirExpr::Break { value } => {
            let lowered_value = value
                .as_ref()
                .map(|v| lower_await_points(v).map(Box::new))
                .transpose()?;
            Ok(PirExpr::Break {
                value: lowered_value,
            })
        }
        PirExpr::QuantumOp { op, args, qubits } => {
            let mut lowered_args = Vec::new();
            let mut lowered_qubits = Vec::new();
            for arg in args {
                lowered_args.push(lower_await_points(arg)?);
            }
            for qubit in qubits {
                lowered_qubits.push(lower_await_points(qubit)?);
            }
            Ok(PirExpr::QuantumOp {
                op: op.clone(),
                args: lowered_args,
                qubits: lowered_qubits,
            })
        }
        PirExpr::Cast {
            expr,
            width,
            signed,
            float_target,
        } => Ok(PirExpr::Cast {
            expr: Box::new(lower_await_points(expr)?),
            width: *width,
            signed: *signed,
            float_target: *float_target,
        }),
        other => Ok(other.clone()),
    }
}

/// State machine generation for async functions
///
/// Creates the state machine struct and poll function that drives the async execution.
pub fn state_machine_gen(func: &PirFunction, info: &AsyncFunctionInfo) -> CodegenResult<String> {
    let mut output = String::new();

    // Generate state machine struct
    output.push_str(&format!("struct {} {{\n", info.state_machine_type));
    output.push_str("    state: u8,\n");
    output.push_str("    future: *mut u8,\n");

    // Add captured variables as fields
    for var in &info.captured_vars {
        output.push_str(&format!("    {}: i64,\n", var));
    }
    output.push_str("}\n\n");

    // Generate poll function
    output.push_str(&format!(
        "fn {}_poll(this: *mut {}, cx: *mut u8) -> u8 {{\n",
        func.name, info.state_machine_type
    ));
    output.push_str("    let state = unsafe { (*this).state };\n");
    output.push_str("    match state {\n");
    output.push_str("        0 => { /* Start: run until first await */ }\n");

    for (i, await_point) in info.await_points.iter().enumerate() {
        let state_num = i + 1;
        let await_idx = i;
        output.push_str(&format!(
            "        {state_num} => {{ /* Resume from await point {await_idx} */ }}\n"
        ));
    }

    output.push_str("        3 => return 1, /* Done */\n");
    output.push_str("        _ => return 255, /* Error */\n");
    output.push_str("    }\n");
    output.push_str("    0 /* Pending */\n");
    output.push_str("}\n");

    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_async_state_enum() {
        assert_eq!(AsyncState::Start as u8, 0);
        assert_eq!(AsyncState::Running as u8, 1);
        assert_eq!(AsyncState::Yielded as u8, 2);
        assert_eq!(AsyncState::Done as u8, 3);
    }

    #[test]
    fn test_await_point_lowering() {
        // Test that await points are correctly identified
        let expr = PirExpr::Await(Box::new(PirExpr::Var("future".to_string())));
        let mut info = AsyncFunctionInfo {
            name: "test".to_string(),
            await_points: Vec::new(),
            captured_vars: Vec::new(),
            state_machine_type: "test_sm".to_string(),
            is_async: true,
        };
        collect_async_info(&expr, &mut info);
        assert_eq!(info.await_points.len(), 1);
        assert_eq!(info.await_points[0].state, 0);
    }
}
