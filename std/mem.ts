// Bundled stdlib module: native memory allocation (std/mem).
//
// Allocation is implemented in Nexa on top of anonymous `mmap` (std/sys), not
// libc malloc. Each allocation carries a 16-byte header containing the
// requested size so `dealloc` can unmap the exact region without a catalog.

import * as sys from "std/sys";

const HEADER_BYTES: i64 = 16;

export function alloc(size: i64): Pointer {
  if (size <= 0) { return std.numToPtr(0); }
  let total: i64 = size + HEADER_BYTES;
  if (total <= size || total <= HEADER_BYTES) { return std.numToPtr(0); }
  let base: Pointer = sys.sysMmap(total);
  if (std.ptrToNum(base) <= 0) { return std.numToPtr(0); }
  std.store64(base, size);
  return std.ptrAdd(base, HEADER_BYTES);
}

export function dealloc(ptr: Pointer): void {
  if (std.ptrToNum(ptr) <= 0) { return; }
  let base: Pointer = std.ptrAdd(ptr, -HEADER_BYTES);
  let size: i64 = std.load64(base);
  if (size <= 0) { return; }
  sys.sysMunmap(base, size + HEADER_BYTES);
}
