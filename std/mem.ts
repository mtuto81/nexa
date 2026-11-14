// Bundled stdlib module: native memory allocation (std/mem).
//
// Allocation is implemented in Nexa on top of anonymous `mmap` (std/sys), not
// libc malloc. Each allocation carries a 16-byte header containing the
// requested size so `dealloc` can unmap the exact region without a catalog.

import * as sys from "std/sys";

const HEADER_BYTES: number = 16;

export function alloc(size: number): Pointer {
  let total: number = size + HEADER_BYTES;
  let base: Pointer = sys.sysMmap(total);
  if (std.ptrToNum(base) < 0) { return base; }
  std.store64(base, size);
  return std.ptrAdd(base, HEADER_BYTES);
}

export function dealloc(ptr: Pointer): void {
  if (std.ptrToNum(ptr) == 0) { return; }
  let base: Pointer = std.ptrAdd(ptr, -HEADER_BYTES);
  let size: number = std.load64(base);
  sys.sysMunmap(base, size + HEADER_BYTES);
}
