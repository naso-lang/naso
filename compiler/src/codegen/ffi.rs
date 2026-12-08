//! FFI call generation for async operations
//!
//! This module generates LLVM IR calls to naso-ffi async functions:
//! - naso_read_async / naso_read_uring
//! - naso_write_async / naso_write_uring
//! - naso_tcp_accept_async / naso_tcp_accept_uring
//! - naso_yield
//! - naso_check_read_completion / naso_check_write_completion / naso_check_accept_completion

#[cfg(feature = "llvm")]
use crate::codegen::error::{CodegenError, CodegenResult};
#[cfg(feature = "llvm")]
use crate::codegen::llvm::module_builder::{LLVMModuleBuilder, CalleeInfo};
#[cfg(feature = "llvm")]
use crate::codegen::llvm::value_builder::LlvmValueBuilder;
#[cfg(feature = "llvm")]
use crate::ir::pir_types::PirExpr;
#[cfg(feature = "llvm")]
use inkwell::values::{BasicValueEnum, FunctionValue, IntValue, PointerValue};
#[cfg(feature = "llvm")]
use inkwell::types::BasicType;
#[cfg(feature = "llvm")]
use inkwell::AddressSpace;
#[cfg(feature = "llvm")]
use std::collections::HashMap;

#[cfg(feature = "llvm")]
/// FFI function declarations for async I/O
pub struct AsyncFfiFunctions<'ctx> {
    pub naso_read_async: FunctionValue<'ctx>,
    pub naso_write_async: FunctionValue<'ctx>,
    pub naso_tcp_accept_async: FunctionValue<'ctx>,
    pub naso_yield: FunctionValue<'ctx>,
    pub naso_check_read_completion: FunctionValue<'ctx>,
    pub naso_check_write_completion: FunctionValue<'ctx>,
    pub naso_check_accept_completion: FunctionValue<'ctx>,
    pub naso_read_uring: FunctionValue<'ctx>,
    pub naso_write_uring: FunctionValue<'ctx>,
    pub naso_tcp_accept_uring: FunctionValue<'ctx>,
}

#[cfg(feature = "llvm")]
impl<'ctx> AsyncFfiFunctions<'ctx> {
    /// Declare all async FFI functions in the module
    pub fn declare_all(
        module_builder: &mut LLVMModuleBuilder<'ctx>,
        value_builder: &mut LlvmValueBuilder<'ctx>,
    ) -> CodegenResult<Self> {
        let int_type = value_builder
            .type_lowering()
            .int_type(crate::codegen::abi::IntWidth::I64);
        let i8_type = value_builder
            .type_lowering()
            .int_type(crate::codegen::abi::IntWidth::I8);
        let ptr_type = value_builder
            .type_lowering()
            .ptr_type(int_type.into(), AddressSpace::from(0));
        let i8_ptr_type = value_builder
            .type_lowering()
            .ptr_type(i8_type.into(), AddressSpace::from(0));

        // naso_read_async(fd: u64, buf_ptr: *mut u8, len: u64, callback: *mut u8) -> u64
        let read_async_fn_type = int_type.fn_type(
            &[
                int_type.into(),
                i8_ptr_type.into(),
                int_type.into(),
                i8_ptr_type.into(),
            ],
            false,
        );
        let naso_read_async = module_builder
            .get_or_declare_ffi_function("naso_read_async", read_async_fn_type)?;

        // naso_write_async(fd: u64, buf_ptr: *const u8, len: u64, callback: *mut u8) -> u64
        let write_async_fn_type = int_type.fn_type(
            &[
                int_type.into(),
                i8_ptr_type.into(),
                int_type.into(),
                i8_ptr_type.into(),
            ],
            false,
        );
        let naso_write_async = module_builder
            .get_or_declare_ffi_function("naso_write_async", write_async_fn_type)?;

        // naso_tcp_accept_async(listener_fd: u64, out_ptr: *mut u64, out_len: u64, callback: *mut u8, callback_len: u64) -> u64
        let accept_async_fn_type = int_type.fn_type(
            &[
                int_type.into(),
                ptr_type.into(),
                int_type.into(),
                i8_ptr_type.into(),
                int_type.into(),
            ],
            false,
        );
        let naso_tcp_accept_async = module_builder
            .get_or_declare_ffi_function("naso_tcp_accept_async", accept_async_fn_type)?;

        // naso_yield() -> u64
        let yield_fn_type = int_type.fn_type(&[], false);
        let naso_yield = module_builder
            .get_or_declare_ffi_function("naso_yield", yield_fn_type)?;

        // naso_check_read_completion(fd: u64) -> u64
        let check_read_fn_type = int_type.fn_type(&[int_type.into()], false);
        let naso_check_read_completion = module_builder
            .get_or_declare_ffi_function("naso_check_read_completion", check_read_fn_type)?;

        // naso_check_write_completion(fd: u64) -> u64
        let check_write_fn_type = int_type.fn_type(&[int_type.into()], false);
        let naso_check_write_completion = module_builder
            .get_or_declare_ffi_function("naso_check_write_completion", check_write_fn_type)?;

        // naso_check_accept_completion(fd: u64) -> u64
        let check_accept_fn_type = int_type.fn_type(&[int_type.into()], false);
        let naso_check_accept_completion = module_builder
            .get_or_declare_ffi_function("naso_check_accept_completion", check_accept_fn_type)?;

        // io_uring variants
        // naso_read_uring(fd: u64, buf_ptr: *mut u8, len: u64, callback: *mut u8) -> u64
        let naso_read_uring = module_builder
            .get_or_declare_ffi_function("naso_read_uring", read_async_fn_type)?;

        // naso_write_uring(fd: u64, buf_ptr: *const u8, len: u64, callback: *mut u8) -> u64
        let naso_write_uring = module_builder
            .get_or_declare_ffi_function("naso_write_uring", write_async_fn_type)?;

        // naso_tcp_accept_uring(listener_fd: u64, out_ptr: *mut u64, callback: *mut u8) -> u64
        let accept_uring_fn_type = int_type.fn_type(
            &[
                int_type.into(),
                ptr_type.into(),
                i8_ptr_type.into(),
            ],
            false,
        );
        let naso_tcp_accept_uring = module_builder
            .get_or_declare_ffi_function("naso_tcp_accept_uring", accept_uring_fn_type)?;

        Ok(Self {
            naso_read_async,
            naso_write_async,
            naso_tcp_accept_async,
            naso_yield,
            naso_check_read_completion,
            naso_check_write_completion,
            naso_check_accept_completion,
            naso_read_uring,
            naso_write_uring,
            naso_tcp_accept_uring,
        })
    }
}

/// Generate a null callback pointer (null *mut u8)
#[cfg(feature = "llvm")]
fn build_null_callback_ptr<'ctx>(
    value_builder: &mut LlvmValueBuilder<'ctx>,
    i8_ptr_type: inkwell::types::PointerType<'ctx>,
) -> CodegenResult<PointerValue<'ctx>> {
    let context = value_builder.type_lowering().context();
    let int_type = context.i64_type();
    let zero = int_type.const_zero();
    let null_ptr = value_builder
        .builder()
        .build_int_to_ptr(zero, i8_ptr_type, "null_callback")
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    Ok(null_ptr)
}

/// Extract IntValue from call result
#[cfg(feature = "llvm")]
fn extract_int_result<'ctx>(
    result: inkwell::values::CallSiteValue<'ctx>,
    fn_name: &str,
) -> CodegenResult<IntValue<'ctx>> {
    match result.try_as_basic_value().basic() {
        Some(BasicValueEnum::IntValue(v)) => Ok(v),
        Some(_) => Err(CodegenError::instruction_with_span(
            format!("{} returned non-int", fn_name),
            crate::ast::Span::default(),
        )),
        None => Err(CodegenError::instruction_with_span(
            format!("{} returned void", fn_name),
            crate::ast::Span::default(),
        )),
    }
}

/// Generate call to naso_read_async
///
/// This initiates an async read operation. The callback is optional (can be null
/// for polling-based completion).
#[cfg(feature = "llvm")]
pub fn gen_naso_read_async<'ctx>(
    ffi: &AsyncFfiFunctions<'ctx>,
    value_builder: &mut LlvmValueBuilder<'ctx>,
    fd: IntValue<'ctx>,
    buf_ptr: PointerValue<'ctx>,
    len: IntValue<'ctx>,
    callback: Option<PointerValue<'ctx>>,
) -> CodegenResult<IntValue<'ctx>> {
    let i8_type = value_builder
        .type_lowering()
        .int_type(crate::codegen::abi::IntWidth::I8);
    let i8_ptr_type = value_builder
        .type_lowering()
        .ptr_type(i8_type.into(), AddressSpace::from(0));
    
    let callback_ptr = callback.unwrap_or_else(|| 
        build_null_callback_ptr(value_builder, i8_ptr_type).unwrap()
    );
    
    let result = value_builder
        .builder()
        .build_call(
            ffi.naso_read_async,
            &[
                fd.into(),
                buf_ptr.into(),
                len.into(),
                callback_ptr.into(),
            ],
            "naso_read_async",
        )
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    extract_int_result(result, "naso_read_async")
}

/// Generate call to naso_write_async
///
/// This initiates an async write operation. The callback is optional (can be null
/// for polling-based completion).
#[cfg(feature = "llvm")]
pub fn gen_naso_write_async<'ctx>(
    ffi: &AsyncFfiFunctions<'ctx>,
    value_builder: &mut LlvmValueBuilder<'ctx>,
    fd: IntValue<'ctx>,
    buf_ptr: PointerValue<'ctx>,
    len: IntValue<'ctx>,
    callback: Option<PointerValue<'ctx>>,
) -> CodegenResult<IntValue<'ctx>> {
    let i8_type = value_builder
        .type_lowering()
        .int_type(crate::codegen::abi::IntWidth::I8);
    let i8_ptr_type = value_builder
        .type_lowering()
        .ptr_type(i8_type.into(), AddressSpace::from(0));
    
    let callback_ptr = callback.unwrap_or_else(|| 
        build_null_callback_ptr(value_builder, i8_ptr_type).unwrap()
    );
    
    let result = value_builder
        .builder()
        .build_call(
            ffi.naso_write_async,
            &[
                fd.into(),
                buf_ptr.into(),
                len.into(),
                callback_ptr.into(),
            ],
            "naso_write_async",
        )
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    extract_int_result(result, "naso_write_async")
}

/// Generate call to naso_tcp_accept_async
///
/// This initiates an async accept operation. The out_ptr should point to a
/// 2-element u64 array to receive [listener_fd, stream_fd].
#[cfg(feature = "llvm")]
pub fn gen_naso_tcp_accept_async<'ctx>(
    ffi: &AsyncFfiFunctions<'ctx>,
    value_builder: &mut LlvmValueBuilder<'ctx>,
    listener_fd: IntValue<'ctx>,
    out_ptr: PointerValue<'ctx>,
    callback: Option<PointerValue<'ctx>>,
) -> CodegenResult<IntValue<'ctx>> {
    let i8_type = value_builder
        .type_lowering()
        .int_type(crate::codegen::abi::IntWidth::I8);
    let i8_ptr_type = value_builder
        .type_lowering()
        .ptr_type(i8_type.into(), AddressSpace::from(0));
    let int_type = value_builder
        .type_lowering()
        .int_type(crate::codegen::abi::IntWidth::I64);
    
    let callback_ptr = callback.unwrap_or_else(|| 
        build_null_callback_ptr(value_builder, i8_ptr_type).unwrap()
    );
    
    let out_len = int_type.const_int(16, false); // 2 * u64 = 16 bytes
    
    let result = value_builder
        .builder()
        .build_call(
            ffi.naso_tcp_accept_async,
            &[
                listener_fd.into(),
                out_ptr.into(),
                out_len.into(),
                callback_ptr.into(),
                int_type.const_int(0, false).into(), // callback_len = 0 for null
            ],
            "naso_tcp_accept_async",
        )
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    extract_int_result(result, "naso_tcp_accept_async")
}

/// Generate call to naso_yield
///
/// This yields control to the async runtime, allowing other tasks to run.
/// Returns 1 on success.
#[cfg(feature = "llvm")]
pub fn gen_await_yield<'ctx>(
    ffi: &AsyncFfiFunctions<'ctx>,
    value_builder: &mut LlvmValueBuilder<'ctx>,
) -> CodegenResult<IntValue<'ctx>> {
    let result = value_builder
        .builder()
        .build_call(ffi.naso_yield, &[], "naso_yield")
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    extract_int_result(result, "naso_yield")
}

/// Generate polling loop for read completion
///
/// This generates code that loops calling naso_check_read_completion until
/// the read operation completes.
#[cfg(feature = "llvm")]
pub fn gen_poll_read_completion<'ctx>(
    ffi: &AsyncFfiFunctions<'ctx>,
    value_builder: &mut LlvmValueBuilder<'ctx>,
    fd: IntValue<'ctx>,
    current_function: inkwell::values::FunctionValue<'ctx>,
) -> CodegenResult<()> {
    let int_type = value_builder
        .type_lowering()
        .int_type(crate::codegen::abi::IntWidth::I64);
    let context = value_builder.type_lowering().context();
    
    // Create basic blocks for the polling loop
    let loop_cond_block = context.append_basic_block(current_function, "poll_read.cond");
    let loop_body_block = context.append_basic_block(current_function, "poll_read.body");
    let loop_done_block = context.append_basic_block(current_function, "poll_read.done");
    
    // Branch to condition check
    value_builder.builder().build_unconditional_branch(loop_cond_block)
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    // Condition block: call naso_check_read_completion
    value_builder.builder().position_at_end(loop_cond_block);
    let check_result = value_builder
        .builder()
        .build_call(
            ffi.naso_check_read_completion,
            &[fd.into()],
            "check_read",
        )
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    let check_val = extract_int_result(check_result, "naso_check_read_completion")?;
    
    // Compare result with 1 (completed)
    let one = int_type.const_int(1, false);
    let completed = value_builder
        .builder()
        .build_int_compare(inkwell::IntPredicate::EQ, check_val, one, "read_completed")
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    // Branch: if completed -> done, else -> body (yield and loop)
    value_builder
        .builder()
        .build_conditional_branch(completed, loop_done_block, loop_body_block)
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    // Body block: yield and loop back
    value_builder.builder().position_at_end(loop_body_block);
    let _ = gen_await_yield(ffi, value_builder)?;
    value_builder.builder().build_unconditional_branch(loop_cond_block)
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    // Done block
    value_builder.builder().position_at_end(loop_done_block);
    
    Ok(())
}

/// Generate polling loop for write completion
#[cfg(feature = "llvm")]
pub fn gen_poll_write_completion<'ctx>(
    ffi: &AsyncFfiFunctions<'ctx>,
    value_builder: &mut LlvmValueBuilder<'ctx>,
    fd: IntValue<'ctx>,
    current_function: inkwell::values::FunctionValue<'ctx>,
) -> CodegenResult<()> {
    let int_type = value_builder
        .type_lowering()
        .int_type(crate::codegen::abi::IntWidth::I64);
    let context = value_builder.type_lowering().context();
    
    let loop_cond_block = context.append_basic_block(current_function, "poll_write.cond");
    let loop_body_block = context.append_basic_block(current_function, "poll_write.body");
    let loop_done_block = context.append_basic_block(current_function, "poll_write.done");
    
    value_builder.builder().build_unconditional_branch(loop_cond_block)
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    value_builder.builder().position_at_end(loop_cond_block);
    let check_result = value_builder
        .builder()
        .build_call(
            ffi.naso_check_write_completion,
            &[fd.into()],
            "check_write",
        )
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    let check_val = extract_int_result(check_result, "naso_check_write_completion")?;
    
    let one = int_type.const_int(1, false);
    let completed = value_builder
        .builder()
        .build_int_compare(inkwell::IntPredicate::EQ, check_val, one, "write_completed")
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    value_builder
        .builder()
        .build_conditional_branch(completed, loop_done_block, loop_body_block)
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    value_builder.builder().position_at_end(loop_body_block);
    let _ = gen_await_yield(ffi, value_builder)?;
    value_builder.builder().build_unconditional_branch(loop_cond_block)
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    value_builder.builder().position_at_end(loop_done_block);
    
    Ok(())
}

/// Generate polling loop for accept completion
#[cfg(feature = "llvm")]
pub fn gen_poll_accept_completion<'ctx>(
    ffi: &AsyncFfiFunctions<'ctx>,
    value_builder: &mut LlvmValueBuilder<'ctx>,
    listener_fd: IntValue<'ctx>,
    current_function: inkwell::values::FunctionValue<'ctx>,
) -> CodegenResult<()> {
    let int_type = value_builder
        .type_lowering()
        .int_type(crate::codegen::abi::IntWidth::I64);
    let context = value_builder.type_lowering().context();
    
    let loop_cond_block = context.append_basic_block(current_function, "poll_accept.cond");
    let loop_body_block = context.append_basic_block(current_function, "poll_accept.body");
    let loop_done_block = context.append_basic_block(current_function, "poll_accept.done");
    
    value_builder.builder().build_unconditional_branch(loop_cond_block)
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    value_builder.builder().position_at_end(loop_cond_block);
    let check_result = value_builder
        .builder()
        .build_call(
            ffi.naso_check_accept_completion,
            &[listener_fd.into()],
            "check_accept",
        )
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    let check_val = extract_int_result(check_result, "naso_check_accept_completion")?;
    
    let one = int_type.const_int(1, false);
    let completed = value_builder
        .builder()
        .build_int_compare(inkwell::IntPredicate::EQ, check_val, one, "accept_completed")
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    value_builder
        .builder()
        .build_conditional_branch(completed, loop_done_block, loop_body_block)
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    value_builder.builder().position_at_end(loop_body_block);
    let _ = gen_await_yield(ffi, value_builder)?;
    value_builder.builder().build_unconditional_branch(loop_cond_block)
        .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
    
    value_builder.builder().position_at_end(loop_done_block);
    
    Ok(())
}

/// Generate io_uring variants for async I/O (higher performance on Linux 5.1+)
#[cfg(feature = "llvm")]
pub mod io_uring {
    use super::*;

    /// Generate call to naso_read_uring
    pub fn gen_naso_read_uring<'ctx>(
        ffi: &AsyncFfiFunctions<'ctx>,
        value_builder: &mut LlvmValueBuilder<'ctx>,
        fd: IntValue<'ctx>,
        buf_ptr: PointerValue<'ctx>,
        len: IntValue<'ctx>,
        callback: Option<PointerValue<'ctx>>,
    ) -> CodegenResult<IntValue<'ctx>> {
        let i8_type = value_builder
            .type_lowering()
            .int_type(crate::codegen::abi::IntWidth::I8);
        let i8_ptr_type = value_builder
            .type_lowering()
            .ptr_type(i8_type.into(), AddressSpace::from(0));
        
        let callback_ptr = callback.unwrap_or_else(|| 
        build_null_callback_ptr(value_builder, i8_ptr_type).unwrap()
    );
        
        let result = value_builder
            .builder()
            .build_call(
                ffi.naso_read_uring,
                &[
                    fd.into(),
                    buf_ptr.into(),
                    len.into(),
                    callback_ptr.into(),
                ],
                "naso_read_uring",
            )
            .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
        
        extract_int_result(result, "naso_read_uring")
    }

    /// Generate call to naso_write_uring
    pub fn gen_naso_write_uring<'ctx>(
        ffi: &AsyncFfiFunctions<'ctx>,
        value_builder: &mut LlvmValueBuilder<'ctx>,
        fd: IntValue<'ctx>,
        buf_ptr: PointerValue<'ctx>,
        len: IntValue<'ctx>,
        callback: Option<PointerValue<'ctx>>,
    ) -> CodegenResult<IntValue<'ctx>> {
        let i8_type = value_builder
            .type_lowering()
            .int_type(crate::codegen::abi::IntWidth::I8);
        let i8_ptr_type = value_builder
            .type_lowering()
            .ptr_type(i8_type.into(), AddressSpace::from(0));
        
        let callback_ptr = callback.unwrap_or_else(|| 
        build_null_callback_ptr(value_builder, i8_ptr_type).unwrap()
    );
        
        let result = value_builder
            .builder()
            .build_call(
                ffi.naso_write_uring,
                &[
                    fd.into(),
                    buf_ptr.into(),
                    len.into(),
                    callback_ptr.into(),
                ],
                "naso_write_uring",
            )
            .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
        
        extract_int_result(result, "naso_write_uring")
    }

    /// Generate call to naso_tcp_accept_uring
    pub fn gen_naso_tcp_accept_uring<'ctx>(
        ffi: &AsyncFfiFunctions<'ctx>,
        value_builder: &mut LlvmValueBuilder<'ctx>,
        listener_fd: IntValue<'ctx>,
        out_ptr: PointerValue<'ctx>,
        callback: Option<PointerValue<'ctx>>,
    ) -> CodegenResult<IntValue<'ctx>> {
        let i8_type = value_builder
            .type_lowering()
            .int_type(crate::codegen::abi::IntWidth::I8);
        let i8_ptr_type = value_builder
            .type_lowering()
            .ptr_type(i8_type.into(), AddressSpace::from(0));
        
        let callback_ptr = callback.unwrap_or_else(|| 
        build_null_callback_ptr(value_builder, i8_ptr_type).unwrap()
    );
        
        let result = value_builder
            .builder()
            .build_call(
                ffi.naso_tcp_accept_uring,
                &[
                    listener_fd.into(),
                    out_ptr.into(),
                    callback_ptr.into(),
                ],
                "naso_tcp_accept_uring",
            )
            .map_err(|e| CodegenError::instruction_with_span(e.to_string(), crate::ast::Span::default()))?;
        
        extract_int_result(result, "naso_tcp_accept_uring")
    }
}

#[cfg(not(feature = "llvm"))]
/// Stub for when LLVM is not available
pub struct AsyncFfiFunctions<'ctx> {
    _phantom: std::marker::PhantomData<&'ctx ()>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_async_ffi_functions_struct() {
        // Just verify the struct compiles
        // Actual tests require LLVM context
    }
}