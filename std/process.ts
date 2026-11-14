// Bundled stdlib module: process group (std/process).
//
// fork/wait/exit are raw Linux syscalls issued through std/sys, with the
// wait-status word stored in Nexa-managed memory. No libc process wrappers
// are declared. exec1/exec2 and the pipe fd accessors remain compiler-baked
// `std.process.*` intrinsics for PATH-searching execvp and the two-fd pipe
// buffer shape.

import * as mem from "std/mem";
import * as sys from "std/sys";

export function fork(): number {
  return sys.sysFork();
}

export function wait(pid: number): number {
  let status: Pointer = mem.alloc(4);
  let result: number = sys.sysWait4(pid, status, 0, std.numToPtr(0));
  let raw: number = std.load32(status);
  mem.dealloc(status);
  if (result < 0) { return result; }
  return (raw / 256) % 256;
}

export function exit(code: number): void {
  sys.sysExit(code);
}
