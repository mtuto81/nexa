// Bundled stdlib module: process group (std/process).
//
// fork/wait/exit are raw Linux syscalls issued through std/sys, with the
// wait-status word stored in Nexa-managed memory. No libc process wrappers
// are declared. Process execution and pipe helpers are compiler-baked
// `std.process.*` intrinsics backed by the bundled Rust runtime.

import * as mem from "std/mem";
import * as sys from "std/sys";

export class ProcessBuffer {
  data: Pointer;
  length: i64;
  constructor(data: Pointer, length: i64) {
    this.data = data;
    this.length = length;
  }
}

export class ProcessResult {
  exitCode: i64;
  stdout: ProcessBuffer;
  stderr: ProcessBuffer;
  constructor(exitCode: i64, stdout: ProcessBuffer, stderr: ProcessBuffer) {
    this.exitCode = exitCode;
    this.stdout = stdout;
    this.stderr = stderr;
  }
}

// A spawned child inherits stdin, stdout, stderr and the environment. Call
// wait() to reap it; dropping the handle does not wait for the child.
export class ChildProcess {
  pid: i64;
  exitCode: i64;
  waited: boolean;
  constructor(pid: i64) {
    this.pid = pid;
    this.exitCode = 0;
    this.waited = false;
  }
  wait(): i64 {
    if (!this.waited) {
      this.exitCode = std.process.waitChild(this.pid);
      this.waited = true;
    }
    return this.exitCode;
  }
}

export function spawn(program: string, args: string[]): ChildProcess {
  return new ChildProcess(std.process.spawn(program, args));
}

// Output buffers are binary and are not NUL-terminated. Free each buffer (or
// call freeResult) when its bytes are no longer needed.
export function freeBuffer(buffer: ProcessBuffer): void {
  if (std.ptrToNum(buffer.data) != 0) { mem.dealloc(buffer.data); }
  buffer.data = std.numToPtr(0);
  buffer.length = 0;
}

export function freeResult(result: ProcessResult): void {
  freeBuffer(result.stdout);
  freeBuffer(result.stderr);
}

export function run(program: string, args: string[]): ProcessResult {
  return std.process.run(program, args);
}

// argv entries after argv[0], copied into an owned string array.
export function args(): string[] {
  return std.process.args();
}

// Return the environment value when set, or the caller's fallback otherwise.
export function env(name: string, fallback: string): string {
  return std.process.env(name, fallback);
}

export function fork(): i64 {
  return sys.sysFork();
}

export function wait(pid: i64): i64 {
  let status: Pointer = mem.alloc(4);
  let result: i64 = sys.sysWait4(pid, status, 0, std.numToPtr(0));
  let raw: i64 = std.load32(status);
  mem.dealloc(status);
  if (result < 0) { return result; }
  return (raw / 256) % 256;
}

export function exit(code: i64): void {
  sys.sysExit(code);
}
