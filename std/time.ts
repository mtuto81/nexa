// Bundled monotonic clock for elapsed-time measurements.
//
// `clock_gettime(CLOCK_MONOTONIC, ...)` is issued directly through std/sys;
// the 16-byte `struct timespec` is built in ordinary Nexa-managed memory.

import * as mem from "std/mem";
import * as sys from "std/sys";

export function nowMs(): number {
  let timespec: Pointer = mem.alloc(16);
  let rc: number = sys.sysClockGettime(sys.CLOCK_MONOTONIC, timespec);
  if (rc < 0) {
    mem.dealloc(timespec);
    return -1;
  }
  let seconds: number = std.load64(timespec);
  let nanoseconds: number = std.load64(std.ptrAdd(timespec, 8));
  mem.dealloc(timespec);
  return seconds * 1000 + nanoseconds / 1000000;
}
