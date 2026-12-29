// Bundled synchronous filesystem module for native command-line programs.
// Binary data is the default; use readTextFile/writeTextFile for text.
//
// All file operations are raw Linux syscalls (std/sys): open/read/write/lseek/
// close. There are no extern "C" declarations and no libc stdio dependency.

import * as mem from "std/mem";
import * as sys from "std/sys";

export class Buffer {
  data: Pointer;
  length: i64;
  constructor(p: Pointer, n: i64) {
    this.data = p;
    this.length = n;
  }
}

export function readFile(path: string): Buffer {
  if (!exists(path)) { return new Buffer(0, 0); }
  let fd: i64 = sys.sysOpen(path, sys.O_RDONLY, 0);
  if (fd < 0) { return new Buffer(0, 0); }
  let length: i64 = sys.sysLseek(fd, 0, sys.SEEK_END);
  if (length <= 0) {
    sys.sysClose(fd);
    return new Buffer(0, 0);
  }
  sys.sysLseek(fd, 0, sys.SEEK_SET);
  let data: Pointer = mem.alloc(length);
  let got: i64 = sys.sysRead(fd, data, length);
  sys.sysClose(fd);
  if (got < 0) { got = 0; }
  return new Buffer(data, got);
}

export function freeBuffer(buffer: Buffer): void {
  if (std.ptrToNum(buffer.data) > 0) { mem.dealloc(buffer.data); }
}

// A single write(2) may be short (e.g. on pipes or near filesystem limits).
// Keep issuing writes until the full buffer is delivered or the kernel errors.
function writeAll(fd: i64, data: Pointer, length: i64): i64 {
  let sent: i64 = 0;
  while (sent < length) {
    let n: i64 = sys.sysWrite(fd, std.ptrAdd(data, sent), length - sent);
    if (n <= 0) { return n; }
    sent = sent + n;
  }
  return sent;
}

export function writeFile(path: string, data: Buffer): i64 {
  let flags: i64 = sys.O_WRONLY + sys.O_CREAT + sys.O_TRUNC;
  let fd: i64 = sys.sysOpen(path, flags, 438);
  if (fd < 0) { return -1; }
  let wrote: i64 = writeAll(fd, data.data, data.length);
  sys.sysClose(fd);
  return wrote;
}

export function appendFile(path: string, data: Buffer): i64 {
  let flags: i64 = sys.O_WRONLY + sys.O_CREAT + sys.O_APPEND;
  let fd: i64 = sys.sysOpen(path, flags, 438);
  if (fd < 0) { return -1; }
  let wrote: i64 = writeAll(fd, data.data, data.length);
  sys.sysClose(fd);
  return wrote;
}

export function readTextFile(path: string): string {
  let buffer: Buffer = readFile(path);
  if (buffer.length == 0) { return ""; }
  let text: string = std.fromCString(buffer.data, buffer.length);
  freeBuffer(buffer);
  return text;
}

export function writeTextFile(path: string, data: string): i64 {
  let flags: i64 = sys.O_WRONLY + sys.O_CREAT + sys.O_TRUNC;
  let fd: i64 = sys.sysOpen(path, flags, 438);
  if (fd < 0) { return -1; }
  let wrote: i64 = writeAll(fd, std.toCString(data), std.strlen(data));
  sys.sysClose(fd);
  return wrote;
}

export function appendTextFile(path: string, data: string): i64 {
  let flags: i64 = sys.O_WRONLY + sys.O_CREAT + sys.O_APPEND;
  let fd: i64 = sys.sysOpen(path, flags, 438);
  if (fd < 0) { return -1; }
  let wrote: i64 = writeAll(fd, std.toCString(data), std.strlen(data));
  sys.sysClose(fd);
  return wrote;
}

export function exists(path: string): boolean {
  return sys.sysAccess(path, 0) == 0;
}

export function remove(path: string): boolean {
  return sys.sysUnlink(path) == 0;
}

export function bufferFromString(data: string): Buffer {
  let length: i64 = std.strlen(data);
  if (length == 0) {
    return new Buffer(0, 0);
  }
  let out: Pointer = mem.alloc(length);
  if (std.ptrToNum(out) <= 0) {
    return new Buffer(0, 0);
  }
  let src: Pointer = std.toCString(data);
  let i: i64 = 0;
  while (i < length) {
    let value: i64 = std.load8(std.ptrAdd(src, i));
    std.store8(std.ptrAdd(out, i), value);
    i = i + 1;
  }
  return new Buffer(out, length);
}
