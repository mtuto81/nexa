# Nexa prototype

This is a deliberately small native TypeScript compiler experiment for
non-web applications.

Nexa is not a browser JavaScript implementation and does not target the DOM,
web APIs, bundlers, or JavaScript compatibility. Its goal is to compile a
native-oriented TypeScript language and standard library directly to Linux
executables.

## Build and run

```sh
cargo run -- examples/arithmetic.ts -o /tmp/nexa-app
/tmp/nexa-app
```

The compiler emits a native ELF object through Cranelift, compiles the
embedded Rust runtime to a static library, and links both with GCC. The sample
program exits with status `42`.

## TypeScript front end

Nexa uses SWC's `swc_ecma_parser` in TypeScript mode as its syntax front end.
This gives Nexa a production-grade parser for TypeScript grammar, including
automatic semicolon insertion, JSX ambiguity handling, and generic-call
ambiguities. The current migration validates the complete SWC module first;
the native lowering adapter is still being expanded over the SWC AST subset.

Nexa now also runs a Rust type-checking pass over that SWC AST before native
lowering. It checks scalar annotations and inference, function parameters and
returns, assignments, arithmetic/logical/comparison operators, conditions,
and calls. A mismatch is reported before GCC or Cranelift runs.

## Type-system boundary

Nexa intentionally uses a native-oriented subset of TypeScript rather than
trying to reproduce every edge case of the JavaScript ecosystem's type model.
The checker will support practical scalar types, local inference, function
signatures, unions where they map cleanly to a native representation, and
useful diagnostics. It will skip most structural-typing compatibility edge
cases and most type-level computation features such as conditional, mapped,
and template-literal type programming.

The pipeline is:

```text
SWC TypeScript AST → Nexa type checking → type erasure → native typed IR → Cranelift
```

Types affect diagnostics and overload/signature decisions, but they do not
survive into the native runtime unless a feature explicitly needs runtime type
information.

Nexa now has a small typed SSA-style IR with value IDs, basic blocks,
concrete `Number`/`Boolean`/`String`/`Any`/`Void` value types, arithmetic,
calls, prints, returns, and reserved phi nodes. Inspect it while compiling with:

```sh
NEXA_DUMP_IR=1 cargo run -- examples/typed.ts -o /tmp/nexa-app
```

The current Cranelift backend still consumes the temporary lowering AST; the
IR is the migration seam for the next backend step. Control-flow block and phi
construction are intentionally next.

## Current subset

- Typed top-level functions, class constructors/methods, module globals, and
  inferred local bindings. Ordinary top-level functions may infer a consistent
  return type; parameters, externs, methods, generics, and closures stay
  explicitly annotated.
- `number`, `boolean`, `string`, `f32`, `f64`, `Pointer`, class/interface, and
  `number[]`/`f32[]`/`f64[]` types, with the documented native ABI restrictions.
- Integer and floating-point arithmetic, comparisons, booleans, string
  concatenation/equality, conditionals, `while`/`for`, `for...of`, returns,
  early-return reachability checks, and function-scope LIFO `defer`.
- Fixed-layout classes, structural field-only interfaces, and object literals
  only when checked against a named interface.
- One-level closures with scalar and reference-counted captures, shared mutable
  capture cells, and reference counting for strings, arrays, class instances,
  closure environments, closures, and mutable capture cells.
- Sized and literal arrays, indexed reads/writes, and `.length`.
- Named and namespace imports, exported functions/classes/module globals, and
  bundled `std/fs`, `std/mem`, `std/net`, `std/process`, and `std/time` modules.
  The bundled modules issue Linux system calls through `std.syscall` and declare
  no native C interface.
- `extern "C"` calls inside `unsafe` blocks, including System V AMD64
  struct-by-value ABI handling for supported layouts.

The checker rejects unsupported TypeScript constructs before native lowering;
`any` cannot enter the raw typed ABI. This is a native TypeScript subset, not a
JavaScript runtime or a claim of full TypeScript compatibility. See
[USAGE.md](USAGE.md) for safety and diagnostic behavior.

The regression suite exercises each core category, including filesystem/time
helpers, process execution, FFI layouts, closures/reference counts, modules,
and diagnostics. Network loopback tests skip their runtime assertions when the
host denies socket creation.

## Dependencies

- Rust 1.97 and Cargo
- Cranelift 0.125 (`codegen`, `frontend`, `module`, `object`)
- SWC 45 (`swc_ecma_parser`, `swc_ecma_ast`, `swc_common`)
- GCC for final linking
- The host Linux C runtime, used by the runtime only for stdio, `strtod`,
  `execvp`/`pipe`, and the allocator backing reference-counted headers; all
  filesystem, network, time, and process control in `std/*` uses raw syscalls.

## Next architectural step

Reference counting now reclaims the heap values the language can currently
create. It does not collect reference cycles; a tracing collector or a
cycle-aware scheme remains the long-term direction for general object graphs.
The standard library can continue to grow as ordinary Nexa modules over the
syscall layer, keeping compiler changes reserved for genuinely new language
semantics.

The platform direction is:

```text
TypeScript source → Nexa type checker → native typed IR → Cranelift/GCC → Linux executable
```

The standard library will be native-focused: filesystem, processes, sockets,
HTTP clients/servers, crypto, concurrency, serialization, and OS integration.
Browser-only APIs are out of scope.

## Parser/checker safety boundary

SWC parsing is completed before any lowering begins, and the checker must
accept the resulting AST before the temporary lowering parser or Cranelift is
invoked. This is covered by a regression test for optional chaining:
SWC accepts `value?.length`, while Nexa rejects the unsupported AST with a
checker error. Unsupported TS grammar therefore cannot silently fall through
as a monomorphic native value.

The unchanged `test.ts` acceptance file now compiles and runs. The typed print
ABI routes boolean expressions to `nexa_print_bool`, so native output uses
`true`/`false` rather than numeric `1`/`0`; numeric and string values use their
own print entry points.

See [ARCHITECTURE.md](ARCHITECTURE.md) for the monomorphic typed-value,
fixed-layout object, closure-environment, and memory-management design.
