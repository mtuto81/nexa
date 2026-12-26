// Builtin std.* dispatch, centralized across the three pipeline stages so that
// each stage no longer hard-codes the internal std.* name strings.
//
// Stage interfaces:
//   - Checker:   stdlib::StdOp::of(name) + stdlib::check_call(...)
//   - Codegen:   stdlib::StdOp::of(name) + stdlib::emit_std_call(...)

use std::collections::HashMap;

use cranelift_codegen::ir::types;
use cranelift_codegen::ir::{FuncRef, Function, InstBuilder, MemFlags, Value};
use cranelift_frontend::{FunctionBuilder, Variable};
use cranelift_module::FuncId;

use crate::checker::FnSig;
use crate::ir::{IrType, Ty};
use crate::Expr;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StdOp {
    Log,
    In,
    ParseNumber,
    ToCString,
    FromCString,
    FuncPtr,
    StrLen,
    CharAt,
    ToF32,
    ToF64,
    ToInt,
    ProcExec1,
    ProcExec2,
    ProcArgs,
    ProcEnv,
    ProcRun,
    ProcSpawn,
    ProcWaitChild,
    ProcPipe,
    ProcPipeRead,
    ProcPipeWrite,
    Syscall,
    Load8,
    Store8,
    Load16,
    Store16,
    Load32,
    Store32,
    Load64,
    Store64,
    PtrAdd,
    PtrToNum,
    NumToPtr,
}

impl StdOp {
    pub fn of(name: &str) -> Option<StdOp> {
        match name {
            "std.log" => Some(StdOp::Log),
            "std.in" => Some(StdOp::In),
            "std.parseNumber" => Some(StdOp::ParseNumber),
            "std.toCString" => Some(StdOp::ToCString),
            "std.fromCString" => Some(StdOp::FromCString),
            "std.funcPtr" => Some(StdOp::FuncPtr),
            "std.strlen" => Some(StdOp::StrLen),
            "std.charAt" => Some(StdOp::CharAt),
            "std.toF32" => Some(StdOp::ToF32),
            "std.toF64" => Some(StdOp::ToF64),
            "std.toInt" => Some(StdOp::ToInt),
            "std.process.exec1" => Some(StdOp::ProcExec1),
            "std.process.exec2" => Some(StdOp::ProcExec2),
            "std.process.args" => Some(StdOp::ProcArgs),
            "std.process.env" => Some(StdOp::ProcEnv),
            "std.process.run" => Some(StdOp::ProcRun),
            "std.process.spawn" => Some(StdOp::ProcSpawn),
            "std.process.waitChild" => Some(StdOp::ProcWaitChild),
            "std.process.pipe" => Some(StdOp::ProcPipe),
            "std.process.pipeReadFd" => Some(StdOp::ProcPipeRead),
            "std.process.pipeWriteFd" => Some(StdOp::ProcPipeWrite),
            "std.syscall" => Some(StdOp::Syscall),
            "std.load8" => Some(StdOp::Load8),
            "std.store8" => Some(StdOp::Store8),
            "std.load16" => Some(StdOp::Load16),
            "std.store16" => Some(StdOp::Store16),
            "std.load32" => Some(StdOp::Load32),
            "std.store32" => Some(StdOp::Store32),
            "std.load64" => Some(StdOp::Load64),
            "std.store64" => Some(StdOp::Store64),
            "std.ptrAdd" => Some(StdOp::PtrAdd),
            "std.ptrToNum" => Some(StdOp::PtrToNum),
            "std.numToPtr" => Some(StdOp::NumToPtr),
            _ => None,
        }
    }

    pub fn ir_type(self) -> IrType {
        match self {
            StdOp::Log => IrType::Void,
            StdOp::In => IrType::String,
            StdOp::ParseNumber => IrType::Number,
            StdOp::ToCString => IrType::Pointer,
            StdOp::FromCString => IrType::String,
            StdOp::FuncPtr => IrType::Pointer,
            StdOp::StrLen => IrType::Number,
            StdOp::CharAt => IrType::String,
            StdOp::ToF32 => IrType::F32,
            StdOp::ToF64 => IrType::F64,
            StdOp::ToInt => IrType::I64,
            StdOp::ProcPipe => IrType::Pointer,
            StdOp::ProcArgs => IrType::StringArray,
            StdOp::ProcEnv => IrType::String,
            StdOp::ProcRun => IrType::Class("ProcessResult"),
            StdOp::ProcSpawn | StdOp::ProcWaitChild => IrType::I64,
            StdOp::ProcExec1
            | StdOp::ProcExec2
            | StdOp::ProcPipeRead
            | StdOp::ProcPipeWrite
            | StdOp::Syscall
            | StdOp::Load8
            | StdOp::Store8
            | StdOp::Load16
            | StdOp::Store16
            | StdOp::Load32
            | StdOp::Store32
            | StdOp::Load64
            | StdOp::Store64
            | StdOp::PtrToNum => IrType::I64,
            StdOp::PtrAdd | StdOp::NumToPtr => IrType::Pointer,
        }
    }
}

// console.log is normalized to std.log at parse time, but the IR lowering's
// log-instruction detection also accepts the legacy alias, matching the
// original behaviour.
// Whether the op validates the types of its argument expressions. Log, In,
// ParseNumber and ToCString type-check their arguments; FuncPtr instead
// resolves a literal function name (and does not type-check the argument),
// matching the original checker ordering.
pub fn checks_argument_types(op: StdOp) -> bool {
    !matches!(op, StdOp::FuncPtr)
}

pub fn check_call(
    op: StdOp,
    n_args: usize,
    arg_types: &[Ty],
    func_ptr_literal: Option<&str>,
    env: &HashMap<String, Ty>,
    fns: &HashMap<String, FnSig>,
) -> Result<Ty, String> {
    match op {
        StdOp::Log => {
            if n_args != 1 {
                return Err("std.log accepts one argument".into());
            }
            let t = arg_types[0];
            if !matches!(t, Ty::Number | Ty::I64 | Ty::U64 | Ty::Boolean | Ty::String | Ty::F32 | Ty::F64) {
                return Err(format!("std.log does not accept {t:?} values in the raw ABI"));
            }
            Ok(Ty::Void)
        }
        StdOp::In => {
            if n_args != 0 {
                return Err("std.in accepts no arguments".into());
            }
            Ok(Ty::String)
        }
        StdOp::ParseNumber => {
            if n_args != 1 {
                return Err("std.parseNumber accepts one argument".into());
            }
            let t = arg_types[0];
            if t != Ty::String && t != Ty::Any {
                return Err(format!("std.parseNumber expects a string, got {t:?}"));
            }
            Ok(Ty::Number)
        }
        StdOp::ToCString => {
            if n_args != 1 {
                return Err("std.toCString accepts one argument".into());
            }
            let t = arg_types[0];
            if t != Ty::String && t != Ty::Any {
                return Err(format!("std.toCString expects a string, got {t:?}"));
            }
            Ok(Ty::Pointer)
        }
        StdOp::FromCString => {
            if n_args != 2 {
                return Err("std.fromCString accepts two arguments".into());
            }
            let p = arg_types[0];
            let n = arg_types[1];
            if p != Ty::Pointer && p != Ty::Any {
                return Err(format!("std.fromCString expects a Pointer, got {p:?}"));
            }
            if !matches!(n, Ty::Number | Ty::I64 | Ty::U64 | Ty::Any) {
                return Err(format!("std.fromCString expects a number length, got {n:?}"));
            }
            Ok(Ty::String)
        }
        StdOp::FuncPtr => {
            if n_args != 1 {
                return Err("std.funcPtr accepts one argument".into());
            }
            let Some(func_name) = func_ptr_literal else {
                return Err("std.funcPtr requires a string literal naming the target function (e.g. std.funcPtr(\"main\"))".into());
            };
            if env.get(func_name) == Some(&Ty::ClosureNumber) {
                return Err(format!(
                    "std.funcPtr cannot take the address of closure/capturing function \"{func_name}\"; closures are not representable as C function pointers"
                ));
            }
            if !fns.contains_key(func_name) {
                return Err(format!("std.funcPtr: unknown function \"{func_name}\""));
            }
            Ok(Ty::Pointer)
        }
        StdOp::StrLen => {
            if n_args != 1 {
                return Err("std.strlen accepts one argument".into());
            }
            let t = arg_types[0];
            if t != Ty::String && t != Ty::Any {
                return Err(format!("std.strlen expects a string, got {t:?}"));
            }
            Ok(Ty::Number)
        }
        StdOp::CharAt => {
            if n_args != 2 {
                return Err("std.charAt accepts two arguments".into());
            }
            let t = arg_types[0];
            let i = arg_types[1];
            if t != Ty::String && t != Ty::Any {
                return Err(format!("std.charAt expects a string, got {t:?}"));
            }
            if !matches!(i, Ty::Number | Ty::I64 | Ty::U64 | Ty::Any) {
                return Err(format!("std.charAt expects a number index, got {i:?}"));
            }
            Ok(Ty::String)
        }
        StdOp::ToF32 | StdOp::ToF64 => {
            if n_args != 1 {
                return Err(format!("{} accepts one argument", if matches!(op, StdOp::ToF32) { "std.toF32" } else { "std.toF64" }));
            }
            let t = arg_types[0];
            if !matches!(t, Ty::Number | Ty::F32 | Ty::F64 | Ty::Any) {
                return Err(format!("{} expects a number, f32, or f64 argument, got {t:?}", if matches!(op, StdOp::ToF32) { "std.toF32" } else { "std.toF64" }));
            }
            Ok(if matches!(op, StdOp::ToF32) { Ty::F32 } else { Ty::F64 })
        }
        StdOp::ToInt => {
            if n_args != 1 {
                return Err("std.toInt accepts one argument".into());
            }
            let t = arg_types[0];
            if !matches!(t, Ty::Number | Ty::F32 | Ty::F64 | Ty::Any) {
                return Err(format!("std.toInt expects a number, f32, or f64 argument, got {t:?}"));
            }
            Ok(Ty::I64)
        }
        StdOp::ProcPipe => {
            if n_args != 0 {
                return Err("std.process.pipe accepts no arguments".into());
            }
            Ok(Ty::Pointer)
        }
        StdOp::ProcExec1 => {
            if n_args != 1 {
                return Err("std.process.exec1 accepts one argument (path)".into());
            }
            if arg_types[0] != Ty::String && arg_types[0] != Ty::Any {
                return Err(format!("std.process.exec1 expects a string path, got {:?}", arg_types[0]));
            }
            Ok(Ty::I64)
        }
        StdOp::ProcExec2 => {
            if n_args != 2 {
                return Err("std.process.exec2 accepts two arguments (path, arg1)".into());
            }
            for t in arg_types {
                if t != &Ty::String && t != &Ty::Any {
                    return Err(format!("std.process.exec2 expects string arguments, got {t:?}"));
                }
            }
            Ok(Ty::I64)
        }
        StdOp::ProcArgs => {
            if n_args != 0 { return Err("std.process.args accepts no arguments".into()); }
            Ok(Ty::StringArray)
        }
        StdOp::ProcEnv => {
            if n_args != 2 { return Err("std.process.env accepts a name and fallback string".into()); }
            for ty in arg_types {
                if !matches!(ty, Ty::String | Ty::Any) { return Err(format!("std.process.env expects string arguments, got {ty:?}")); }
            }
            Ok(Ty::String)
        }
        StdOp::ProcRun => {
            if n_args != 2 { return Err("std.process.run accepts a program string and string[] arguments".into()); }
            if !matches!(arg_types[0], Ty::String | Ty::Any) { return Err(format!("std.process.run expects a string program, got {:?}", arg_types[0])); }
            if !matches!(arg_types[1], Ty::StringArray | Ty::Any) { return Err(format!("std.process.run expects string[] arguments, got {:?}", arg_types[1])); }
            Ok(Ty::Class(crate::leak_str("ProcessResult")))
        }
        StdOp::ProcSpawn => {
            if n_args != 2 { return Err("std.process.spawn accepts a program string and string[] arguments".into()); }
            if !matches!(arg_types[0], Ty::String | Ty::Any) || !matches!(arg_types[1], Ty::StringArray | Ty::Any) {
                return Err("std.process.spawn expects a string and string[]".into());
            }
            Ok(Ty::I64)
        }
        StdOp::ProcWaitChild => {
            if n_args != 1 || !matches!(arg_types[0], Ty::I64 | Ty::Any) { return Err("std.process.waitChild expects an i64 pid".into()); }
            Ok(Ty::I64)
        }
        StdOp::ProcPipeRead | StdOp::ProcPipeWrite => {
            if n_args != 1 {
                return Err("pipe fd accessors accept one argument (pipe pointer)".into());
            }
            if arg_types[0] != Ty::Pointer && arg_types[0] != Ty::Any {
                return Err(format!("std.process.pipe*Fd expects a Pointer, got {:?}", arg_types[0]));
            }
            Ok(Ty::I64)
        }
        StdOp::Syscall => {
            if n_args != 7 {
                return Err("std.syscall accepts seven arguments (number, a1..a6)".into());
            }
            for (index, t) in arg_types.iter().enumerate() {
                if !matches!(t, Ty::Number | Ty::I64 | Ty::U64 | Ty::F32 | Ty::F64 | Ty::Pointer | Ty::Boolean | Ty::Any) {
                    return Err(format!("std.syscall argument {} must be an integer/Pointer, got {t:?}", index + 1));
                }
            }
            Ok(Ty::I64)
        }
        StdOp::Load8 | StdOp::Load16 | StdOp::Load32 | StdOp::Load64 => {
            if n_args != 1 {
                return Err("std.loadN accepts one Pointer argument".into());
            }
            if arg_types[0] != Ty::Pointer && arg_types[0] != Ty::Any {
                return Err(format!("std.loadN expects a Pointer, got {:?}", arg_types[0]));
            }
            Ok(Ty::I64)
        }
        StdOp::Store8 | StdOp::Store16 | StdOp::Store32 | StdOp::Store64 => {
            if n_args != 2 {
                return Err("std.storeN accepts a Pointer and a number".into());
            }
            if arg_types[0] != Ty::Pointer && arg_types[0] != Ty::Any {
                return Err(format!("std.storeN expects a Pointer, got {:?}", arg_types[0]));
            }
            if !matches!(arg_types[1], Ty::Number | Ty::I64 | Ty::U64 | Ty::Boolean | Ty::Any) {
                return Err(format!("std.storeN expects an integer value, got {:?}", arg_types[1]));
            }
            Ok(Ty::I64)
        }
        StdOp::PtrAdd => {
            if n_args != 2 {
                return Err("std.ptrAdd accepts a Pointer and a byte offset".into());
            }
            if arg_types[0] != Ty::Pointer && arg_types[0] != Ty::Any {
                return Err(format!("std.ptrAdd expects a Pointer, got {:?}", arg_types[0]));
            }
            if !matches!(arg_types[1], Ty::Number | Ty::I64 | Ty::U64 | Ty::Any) {
                return Err(format!("std.ptrAdd expects a number offset, got {:?}", arg_types[1]));
            }
            Ok(Ty::Pointer)
        }
        StdOp::PtrToNum => {
            if n_args != 1 {
                return Err("std.ptrToNum accepts one Pointer argument".into());
            }
            if arg_types[0] != Ty::Pointer && arg_types[0] != Ty::Any {
                return Err(format!("std.ptrToNum expects a Pointer, got {:?}", arg_types[0]));
            }
            Ok(Ty::I64)
        }
        StdOp::NumToPtr => {
            if n_args != 1 {
                return Err("std.numToPtr accepts one number argument".into());
            }
            if !matches!(arg_types[0], Ty::Number | Ty::I64 | Ty::U64 | Ty::Any) {
                return Err(format!("std.numToPtr expects a number, got {:?}", arg_types[0]));
            }
            Ok(Ty::Pointer)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StdFunc {
    PrintCStr,
    PrintI64,
    PrintU64,
    PrintBool,
    PrintF64,
    PrintF32,
    StdInLine,
    ParseNumber,
    FromCString,
    StrLen,
    CharAt,
    ProcExec1,
    ProcExec2,
    ProcArgs,
    ProcEnv,
    ProcRun,
    ProcSpawn,
    ProcWaitChild,
    ProcPipe,
    ProcPipeRead,
    ProcPipeWrite,
    Syscall,
}

/// Context surface the codegen's std.* emission needs from the compiler.
pub trait StdEmitter {
    fn emit_expr(&mut self, b: &mut FunctionBuilder, e: &Expr, vars: &HashMap<String, Variable>) -> Result<Value, String>;
    /// Emit an argument expression and register it for release if it is an
    /// owned temporary. Ops whose result aliases an argument (e.g.
    /// `std.toCString`) must keep using `emit_expr` instead.
    fn emit_arg(&mut self, b: &mut FunctionBuilder, e: &Expr, vars: &HashMap<String, Variable>) -> Result<Value, String> {
        self.emit_expr(b, e, vars)
    }
    // The statically-known type of an expression (codegen's expr_kind).
    fn expr_ir_kind(&self, _e: &Expr) -> IrType {
        IrType::Any
    }
    fn runtime_func(&self, f: StdFunc) -> FuncId;
    fn func_id(&self, name: &str) -> Option<FuncId>;
    fn declare_func_in_func(&mut self, id: FuncId, func: &mut Function) -> FuncRef;
}

pub fn emit_std_call(
    ctx: &mut impl StdEmitter,
    b: &mut FunctionBuilder,
    op: StdOp,
    args: &[Expr],
    vars: &HashMap<String, Variable>,
) -> Result<Value, String> {
    match op {
        StdOp::Log => {
            if args.len() != 1 {
                return Err("std.log accepts one expression".into());
            }
            let x = ctx.emit_arg(b, &args[0], vars)?;
            let fid = match ctx.expr_ir_kind(&args[0]) {
                IrType::String => ctx.runtime_func(StdFunc::PrintCStr),
                IrType::Boolean => ctx.runtime_func(StdFunc::PrintBool),
                IrType::Number | IrType::F64 => ctx.runtime_func(StdFunc::PrintF64),
                IrType::F32 => ctx.runtime_func(StdFunc::PrintF32),
                IrType::I64 => ctx.runtime_func(StdFunc::PrintI64),
                IrType::U64 => ctx.runtime_func(StdFunc::PrintU64),
                _ => ctx.runtime_func(StdFunc::PrintI64),
            };
            let callee = ctx.declare_func_in_func(fid, b.func);
            let call = b.ins().call(callee, &[x]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::In => {
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::StdInLine), b.func);
            let call = b.ins().call(callee, &[]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ParseNumber => {
            if args.len() != 1 {
                return Err("std.parseNumber accepts one expression".into());
            }
            let x = ctx.emit_arg(b, &args[0], vars)?;
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ParseNumber), b.func);
            let call = b.ins().call(callee, &[x]);
            let raw = b.func.dfg.inst_results(call)[0];
            Ok(b.ins().bitcast(types::F64, MemFlags::new(), raw))
        }
        StdOp::ToInt => {
            if args.len() != 1 {
                return Err("std.toInt accepts one expression".into());
            }
            let x = ctx.emit_arg(b, &args[0], vars)?;
            Ok(match ctx.expr_ir_kind(&args[0]) {
                IrType::Number | IrType::F64 => b.ins().fcvt_to_sint(types::I64, x),
                IrType::F32 => b.ins().fcvt_to_sint(types::I64, x),
                IrType::U64 => x,
                _ => x,
            })
        }
        StdOp::ToF32 => {
            if args.len() != 1 {
                return Err("std.toF32 accepts one expression".into());
            }
            let x = ctx.emit_arg(b, &args[0], vars)?;
            Ok(match ctx.expr_ir_kind(&args[0]) {
                IrType::Number | IrType::F64 => b.ins().fdemote(types::F32, x),
                IrType::F32 => x,
                IrType::U64 => b.ins().fcvt_from_uint(types::F32, x),
                _ => b.ins().fcvt_from_sint(types::F32, x),
            })
        }
        StdOp::ToF64 => {
            if args.len() != 1 {
                return Err("std.toF64 accepts one expression".into());
            }
            let x = ctx.emit_arg(b, &args[0], vars)?;
            Ok(match ctx.expr_ir_kind(&args[0]) {
                IrType::F32 => b.ins().fpromote(types::F64, x),
                IrType::Number | IrType::F64 => x,
                IrType::U64 => b.ins().fcvt_from_uint(types::F64, x),
                _ => b.ins().fcvt_from_sint(types::F64, x),
            })
        }
        StdOp::ToCString => {
            if args.len() != 1 {
                return Err("std.toCString accepts one expression".into());
            }
            let x = ctx.emit_expr(b, &args[0], vars)?;
            let mask = b.ins().iconst(types::I64, 0x3FFF_FFFF_FFFF_FFFF);
            Ok(b.ins().band(x, mask))
        }
        StdOp::FromCString => {
            if args.len() != 2 {
                return Err("std.fromCString accepts two expressions".into());
            }
            let ptr = ctx.emit_arg(b, &args[0], vars)?;
            let len = ctx.emit_arg(b, &args[1], vars)?;
            let len = match ctx.expr_ir_kind(&args[1]) { IrType::Number | IrType::F32 | IrType::F64 => b.ins().fcvt_to_sint(types::I64, len), _ => len };
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::FromCString), b.func);
            let call = b.ins().call(callee, &[ptr, len]);
            let out = b.func.dfg.inst_results(call)[0];
            // Tag the freshly copied buffer as a Nexa string (stores the pointer
            // in the low bits, sets the same INT64_MIN tag bit that toCString
            // masks off), so the result works in concatenation, std.log, etc.
            //
            // COPYING, not sharing (the inverse direction is deliberately
            // asymmetric):
            //   - std.toCString SHARES the source string's buffer -- it just
            //     masks off the tag and hands back the same memory, so the
            //     Pointer aliases the string and is only valid while the
            //     original string lives.
            //   - std.fromCString COPIES: nexa_from_cstring allocates an
            //     independent buffer and memcpy's `len` bytes into it. The
            //     resulting string remains valid even if the source Pointer's
            //     memory is later freed or overwritten.
            let tag = b.ins().iconst(types::I64, i64::MIN);
            Ok(b.ins().bor(out, tag))
        }
        StdOp::StrLen => {
            if args.len() != 1 {
                return Err("std.strlen accepts one expression".into());
            }
            let x = ctx.emit_arg(b, &args[0], vars)?;
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::StrLen), b.func);
            let call = b.ins().call(callee, &[x]);
            let raw = b.func.dfg.inst_results(call)[0];
            Ok(b.ins().fcvt_from_sint(types::F64, raw))
        }
        StdOp::CharAt => {
            if args.len() != 2 {
                return Err("std.charAt accepts two expressions".into());
            }
            let s = ctx.emit_arg(b, &args[0], vars)?;
            let i = ctx.emit_arg(b, &args[1], vars)?;
            let i = match ctx.expr_ir_kind(&args[1]) { IrType::Number | IrType::F32 | IrType::F64 => b.ins().fcvt_to_sint(types::I64, i), _ => i };
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::CharAt), b.func);
            let call = b.ins().call(callee, &[s, i]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ProcExec1 => {
            if args.len() != 1 {
                return Err("std.process.exec1 accepts one expression".into());
            }
            let p = ctx.emit_arg(b, &args[0], vars)?;
            let mask = b.ins().iconst(types::I64, 0x3FFF_FFFF_FFFF_FFFF);
            let p = b.ins().band(p, mask);
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ProcExec1), b.func);
            let call = b.ins().call(callee, &[p]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ProcExec2 => {
            if args.len() != 2 {
                return Err("std.process.exec2 accepts two expressions".into());
            }
            let p = ctx.emit_arg(b, &args[0], vars)?;
            let a = ctx.emit_arg(b, &args[1], vars)?;
            let mask = b.ins().iconst(types::I64, 0x3FFF_FFFF_FFFF_FFFF);
            let p = b.ins().band(p, mask);
            let a = b.ins().band(a, mask);
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ProcExec2), b.func);
            let call = b.ins().call(callee, &[p, a]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ProcArgs => {
            if !args.is_empty() { return Err("std.process.args accepts no expressions".into()); }
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ProcArgs), b.func);
            let call = b.ins().call(callee, &[]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ProcEnv => {
            if args.len() != 2 { return Err("std.process.env accepts two expressions".into()); }
            let name = ctx.emit_arg(b, &args[0], vars)?;
            let fallback = ctx.emit_arg(b, &args[1], vars)?;
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ProcEnv), b.func);
            let call = b.ins().call(callee, &[name, fallback]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ProcRun => {
            if args.len() != 2 { return Err("std.process.run accepts two expressions".into()); }
            let program = ctx.emit_arg(b, &args[0], vars)?;
            let arguments = ctx.emit_arg(b, &args[1], vars)?;
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ProcRun), b.func);
            let call = b.ins().call(callee, &[program, arguments]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ProcSpawn => {
            let program = ctx.emit_arg(b, &args[0], vars)?;
            let arguments = ctx.emit_arg(b, &args[1], vars)?;
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ProcSpawn), b.func);
            let call = b.ins().call(callee, &[program, arguments]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ProcWaitChild => {
            let pid = ctx.emit_arg(b, &args[0], vars)?;
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ProcWaitChild), b.func);
            let call = b.ins().call(callee, &[pid]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ProcPipe => {
            if !args.is_empty() {
                return Err("std.process.pipe accepts no expressions".into());
            }
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ProcPipe), b.func);
            let call = b.ins().call(callee, &[]);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ProcPipeRead => {
            if args.len() != 1 {
                return Err("std.process.pipeReadFd accepts one expression".into());
            }
            let xs = emit_syscall_args(ctx, b, args, vars)?;
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ProcPipeRead), b.func);
            let call = b.ins().call(callee, &xs);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::ProcPipeWrite => {
            if args.len() != 1 {
                return Err("std.process.pipeWriteFd accepts one expression".into());
            }
            let xs = emit_syscall_args(ctx, b, args, vars)?;
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::ProcPipeWrite), b.func);
            let call = b.ins().call(callee, &xs);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::Syscall => {
            if args.len() != 7 {
                return Err("std.syscall accepts seven expressions".into());
            }
            let xs = emit_syscall_args(ctx, b, args, vars)?;
            let callee = ctx.declare_func_in_func(ctx.runtime_func(StdFunc::Syscall), b.func);
            let call = b.ins().call(callee, &xs);
            Ok(b.func.dfg.inst_results(call)[0])
        }
        StdOp::Load8 | StdOp::Load16 | StdOp::Load32 | StdOp::Load64 => {
            if args.len() != 1 {
                return Err("std.loadN accepts one expression".into());
            }
            let ptr = ctx.emit_arg(b, &args[0], vars)?;
            let flags = MemFlags::new();
            Ok(match op {
                StdOp::Load8 => {
                    let x = b.ins().load(types::I8, flags, ptr, 0);
                    b.ins().uextend(types::I64, x)
                }
                StdOp::Load16 => {
                    let x = b.ins().load(types::I16, flags, ptr, 0);
                    b.ins().uextend(types::I64, x)
                }
                StdOp::Load32 => {
                    let x = b.ins().load(types::I32, flags, ptr, 0);
                    b.ins().uextend(types::I64, x)
                }
                _ => b.ins().load(types::I64, flags, ptr, 0),
            })
        }
        StdOp::Store8 | StdOp::Store16 | StdOp::Store32 | StdOp::Store64 => {
            if args.len() != 2 {
                return Err("std.storeN accepts two expressions".into());
            }
            let ptr = ctx.emit_arg(b, &args[0], vars)?;
            let value = ctx.emit_arg(b, &args[1], vars)?;
            let value = match ctx.expr_ir_kind(&args[1]) { IrType::Number | IrType::F32 | IrType::F64 => b.ins().fcvt_to_sint(types::I64, value), _ => value };
            let flags = MemFlags::new();
            match op {
                StdOp::Store8 => {
                    let narrowed = b.ins().ireduce(types::I8, value);
                    b.ins().store(flags, narrowed, ptr, 0);
                }
                StdOp::Store16 => {
                    let narrowed = b.ins().ireduce(types::I16, value);
                    b.ins().store(flags, narrowed, ptr, 0);
                }
                StdOp::Store32 => {
                    let narrowed = b.ins().ireduce(types::I32, value);
                    b.ins().store(flags, narrowed, ptr, 0);
                }
                _ => {
                    b.ins().store(flags, value, ptr, 0);
                }
            };
            Ok(value)
        }
        StdOp::PtrAdd => {
            if args.len() != 2 {
                return Err("std.ptrAdd accepts two expressions".into());
            }
            let ptr = ctx.emit_arg(b, &args[0], vars)?;
            let offset = ctx.emit_arg(b, &args[1], vars)?;
            let offset = match ctx.expr_ir_kind(&args[1]) { IrType::Number | IrType::F32 | IrType::F64 => b.ins().fcvt_to_sint(types::I64, offset), _ => offset };
            Ok(b.ins().iadd(ptr, offset))
        }
        StdOp::PtrToNum | StdOp::NumToPtr => {
            if args.len() != 1 {
                return Err("std pointer conversions accept one expression".into());
            }
            // Pointer conversions hand back a view of the argument's storage;
            // releasing the source here would dangle the result.
            let value = ctx.emit_expr(b, &args[0], vars)?;
            if matches!(op, StdOp::NumToPtr) && matches!(ctx.expr_ir_kind(&args[0]), IrType::Number | IrType::F32 | IrType::F64) {
                Ok(b.ins().fcvt_to_sint(types::I64, value))
            } else {
                Ok(value)
            }
        }
        StdOp::FuncPtr => {
            if args.len() != 1 {
                return Err("std.funcPtr accepts one expression".into());
            }
            let func_name = if let Expr::Str(s) = &args[0] {
                String::from_utf8(s.clone()).map_err(|_| "std.funcPtr requires a UTF-8 string literal".to_string())?
            } else {
                return Err("std.funcPtr requires a string literal".into());
            };
            let id = ctx
                .func_id(&func_name)
                .ok_or_else(|| format!("std.funcPtr: unknown function \"{func_name}\""))?;
            let func_ref = ctx.declare_func_in_func(id, b.func);
            Ok(b.ins().func_addr(types::I64, func_ref))
        }
    }
}

fn emit_arg_exprs(
    ctx: &mut impl StdEmitter,
    b: &mut FunctionBuilder,
    args: &[Expr],
    vars: &HashMap<String, Variable>,
) -> Result<Vec<Value>, String> {
    let mut xs = Vec::with_capacity(args.len());
    for a in args {
        xs.push(ctx.emit_arg(b, a, vars)?);
    }
    Ok(xs)
}

fn emit_syscall_args(
    ctx: &mut impl StdEmitter,
    b: &mut FunctionBuilder,
    args: &[Expr],
    vars: &HashMap<String, Variable>,
) -> Result<Vec<Value>, String> {
    let mut xs = Vec::with_capacity(args.len());
    for arg in args {
        let integer = match arg {
            Expr::Num(value) => b.ins().iconst(types::I64, *value),
            Expr::UNum(value) => b.ins().iconst(types::I64, *value as i64),
            _ => {
                let value = ctx.emit_arg(b, arg, vars)?;
                match ctx.expr_ir_kind(arg) {
                    IrType::Number | IrType::F32 | IrType::F64 => b.ins().fcvt_to_sint(types::I64, value),
                    _ => value,
                }
            }
        };
        xs.push(integer);
    }
    Ok(xs)
}
