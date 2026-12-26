# Nexa native runtime architecture

## Compiler pipeline

The production driver parses TypeScript with SWC, checks that module, and
lowers the same AST to Nexa's native HIR in `src/lowering.rs`. The HIR is then
monomorphized and emitted by Cranelift. The old hand-written parser is retained
only for historical unit tests; it is not part of the compiler binary.
Nexa-specific `unsafe` and `defer` markers are blanked for SWC while preserving
byte offsets, and restored or checked by the adapter using the original source.

## Core representation strategy

Nexa uses type-directed monomorphization. The Rust type checker resolves
concrete types before lowering, and Cranelift receives raw machine values
whenever the type is fully known:

```text
number  → IEEE-754 binary64 (`f64`)
i64     → signed 64-bit integer
u64     → unsigned 64-bit integer
boolean → i8/i64 machine value
string  → pointer + length / runtime string handle
class   → typed fixed-layout pointer
any     → boxed dynamic Value
```

The boxed path is reserved for `any`, unresolved dynamic property access, and
unions that cannot be narrowed. Typed function calls do not pay a boxing cost.

## Objects and classes

Every statically known class gets a compile-time layout. Fields have fixed
offsets and typed storage, similar to a C struct. Interfaces contribute type
checking but do not require runtime objects.

Dynamic object literals and `any`-typed objects use a separate shape/property
runtime. That path is intentionally isolated from ordinary monomorphic class
access.

## Closures

A closure is represented as:

```text
code pointer + environment pointer
```

The capture analysis runs before Cranelift lowering. Non-captured locals remain
ordinary Cranelift values or stack slots. Captured mutable locals are placed in
heap cells shared by the enclosing function and closure environment, preserving
TypeScript/JavaScript capture-by-reference behavior.

## Memory management

Heap values carry a reference-counted header. Strings, arrays, class instances,
closures, closure environments, and mutable capture cells are all RC kinds; the
runtime tracks live allocations so a stale or double release is diagnosed rather
than silently corrupting memory. Reclamation is deterministic: code generation
retains on copy and releases on assignment replacement, scope exit, and each
iteration of a loop body, while the runtime deep-drops RC fields inside classes
and closure environments. Reference cycles are not collected yet.

The native runtime itself is written in Rust and compiled to a static library by
the driver. Its C ABI surface is deliberately small: allocation and RC
operations, string/array/class/closure primitives, printing, and a raw
`nexa_syscall6` entry point. Filesystem, time, network, and process control live
in ordinary Nexa `std/*` modules that call `std.syscall` directly, so the
standard library does not declare a native C interface. Any future core-language
feature that seems to need an OS call baked into codegen is a design smell; OS
dependency belongs in the library layer.

## Runtime boundary

The compiler emits Cranelift code that calls a fixed set of C-ABI runtime
symbols. The runtime is linked from an embedded, hash-cached Rust `staticlib`.
Native OS access reaches generated code only through `std.syscall`, which lowers
to `nexa_syscall6` and the Linux syscall ABI (rax for the number, rdi/rsi/rdx/
r10/r8/r9 for arguments). This keeps the compiler core free of direct libc or
OS dependencies and lets `std/*` remain swappable library code.
