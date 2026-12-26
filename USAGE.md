# Nexa usage notes

## Safety model

`number` uses IEEE-754 binary64 semantics: integer-valued, fractional, and
negative values are all represented as `f64`. It exactly represents integers
only through ±2^53; use `i64` or `u64` for exact 64-bit integer values and
integer-oriented OS/FFI APIs. `i64` is signed, while `u64` is non-negative.

Nexa checks ordinary top-level TypeScript functions before native code generation. Function parameters must have concrete type annotations. A top-level function may omit its return annotation when its body returns concrete values of one exactly consistent type; Nexa records that inferred type in the checked function signature before lowering. A body with no return statements is inferred as `void`. Return types are not widened or unified.

For a non-`void` function, Nexa performs control-flow reachability analysis and accepts it only when it can prove that execution cannot fall through to the end. This includes an `if`/`else` whose two branches return, returns nested in blocks, early returns followed by a complete remaining path, unconditional `while (true)` / `for (;;)` loops (which may return from inside the loop or loop forever), and a final call to a known process-exit function. A conditional loop such as `while (ready)` is not assumed infinite, and must be followed by a return or another proven non-fallthrough path.

Extern function parameters and return types must be explicitly annotated because their ABI is defined at the foreign-function boundary. Generic functions, class methods, and closure/arrow functions also require explicit return annotations; return-type inference is limited to ordinary top-level functions.

## Compiler diagnostics

TypeScript syntax errors, Nexa lexer/parser errors, checker errors, and module-resolution validation errors use `<file>:<line>:<column>: error: <message>`. Imported modules retain their own filename and source positions even though the compiler flattens modules internally. Expression and statement errors point to their AST span; some declaration-level checks point to the containing declaration, while malformed custom `extern` declarations point to the start of the extern block. Circular imports point to the import that closes the cycle. Lines and columns are one-based, with columns counted in UTF-16 code units.

Errors that occur after source parsing (for example, native code-generation or linker failures) may not have a source span and can still be reported without a TypeScript location.

## Standard library and system calls

The bundled `std/fs`, `std/mem`, `std/net`, `std/process`, and `std/time` modules
perform Linux system calls directly through `std.syscall`. They do not declare
`extern "C"` interfaces, so ordinary programs do not need unsafe blocks just to
read a file, open a socket, or query the clock. `std.process.exec1`/`exec2` and
the pipe-fd accessors remain compiler-baked because they provide PATH lookup and
a two-descriptor result shape. `std.process.args()` returns the command-line
arguments as an owned `string[]` (excluding the executable name), and
`std.process.env(name, fallback)` returns an environment value or the supplied
fallback as an owned string. `std.process.run(program, args)` waits for a child
and returns a `ProcessResult` with `exitCode`, `stdout`, and `stderr`. Each
`ProcessBuffer` exposes raw `data: Pointer` and `length: i64`; the bytes are not
NUL-terminated. Call `std.process.freeResult(result)` when finished.
`std.process.spawn(program, args)` instead returns a `ChildProcess` handle.
Its `wait()` method waits for and reaps the child, caching the exit code for
subsequent calls. The child inherits stdin, stdout, stderr, and the environment.
Always call `wait()` on a successfully spawned child; dropping the handle does
not reap it. A failed executable launch returns 127 from `wait()`; a fork or
wait failure returns 126. Signal termination returns 128 plus the signal number.
Arguments are passed separately, without shell splitting. Use `run` to capture
output; text-specific process helpers are not part of this API yet.

## Reference counting

Strings, arrays, class instances, closures, closure environments, and mutable
capture cells are reference counted. Assignment and return transfer an owned
reference, borrowing a value retains it for the new owner, and scope exit
releases locals. Loop bodies release values declared inside the body on every
iteration. A stale or double release aborts with
`nexa: invalid or already-released Nexa RC pointer`. Cycles are not collected.
