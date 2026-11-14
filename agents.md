Core design principles (still binding going forward)

These aren't phases — they're constraints on how every future phase gets built, added after enough of the language existed to see the pattern clearly. Revisit this section before speccing any new capability.

1. The core language stays bare-minimum; capability grows through libraries, not compiler features. Before speccing anything new, ask: does this require touching parser.rs/checker.rs/codegen.rs, or can it be written as an ordinary .ts file using what the core already provides (extern "C", unsafe, Pointer, classes, generics, the namespace-import system)? If it can be a library, it should be one — living under std/ (if broadly useful, e.g. std/net.ts, std/process.ts, std/mem.ts) or as an ordinary importable user module otherwise. Compiler/checker/codegen changes are reserved for things that are genuinely inexpressible without them (closures, generics, structural interfaces, object literals, defer — real language semantics, not glue code). This keeps the safety-critical core (the any-rejection model, the value-tagging discipline, the struct-ABI classification) small enough to stay auditable as the project grows.

2. The compiler/codegen core must never hard-depend on libc or an OS being present — "freestanding-ish." Core language semantics (arithmetic, closures, classes, generics, control flow) must remain expressible as pure computation and memory operations, with no libc call baked into the compiler or codegen itself. All OS/libc dependency (malloc/free, printf/fgets/strtod, sockets, process control) must live in std modules — which is already how std/net.ts, std/process.ts, and std/mem.ts are structured, and should stay that way as std grows.

This does not mean Nexa targets freestanding/kernel/embedded environments today — the current std is fully libc-dependent by design, and that's correct for the current goal (native desktop/CLI/server programs on a real OS). What it means is: because OS dependency is cleanly isolated to swappable std modules rather than baked into the compiler, a future freestanding target (kernel-level, embedded, no_std-equivalent — see Phase 8) would only require writing an alternative minimal std implementation against that environment's primitives, not modifying the compiler core at all. Any future core-language feature that seems to need a libc call baked directly into codegen should be treated as a design smell worth stopping on, not a shortcut worth taking.





2. run all tests through each new feature
