// Bundled synchronous filesystem module for native command-line programs.
// Binary data is the default; use readTextFile/writeTextFile for text.
//
// All file operations are raw Linux syscalls (std/sys): open/read/write/lseek/
// close. There are no extern "C" declarations and no libc stdio dependency.

import * as mem from "std/mem";
import * as sys from "std/sys";

export class Buffer {
  data: Pointer;
  length: number;
  constructor(p: Pointer, n: number) {
    this.data = p;
    this.length = n;
  }
}

export function readFile(path: string): Buffer {
  if (!exists(path)) { return new Buffer(0, 0); }
  let fd: number = sys.sysOpen(path, sys.O_RDONLY, 0);
  if (fd < 0) { return new Buffer(0, 0); }
  let length: number = sys.sysLseek(fd, 0, sys.SEEK_END);
  if (length <= 0) {
    sys.sysClose(fd);
    return new Buffer(0, 0);
  }
  sys.sysLseek(fd, 0, sys.SEEK_SET);
  let data: Pointer = mem.alloc(length);
  let got: number = sys.sysRead(fd, data, length);
  sys.sysClose(fd);
  if (got < 0) { got = 0; }
  return new Buffer(data, got);
}

export function freeBuffer(buffer: Buffer): void {
  if (std.ptrToNum(buffer.data) != 0) { mem.dealloc(buffer.data); }
}

export function writeFile(path: string, data: Buffer): number {
  let flags: number = sys.O_WRONLY + sys.O_CREAT + sys.O_TRUNC;
  let fd: number = sys.sysOpen(path, flags, 438);
  if (fd < 0) { return -1; }
  let wrote: number = sys.sysWrite(fd, data.data, data.length);
  sys.sysClose(fd);
  return wrote;
}

export function appendFile(path: string, data: Buffer): number {
  let flags: number = sys.O_WRONLY + sys.O_CREAT + sys.O_APPEND;
  let fd: number = sys.sysOpen(path, flags, 438);
  if (fd < 0) { return -1; }
  let wrote: number = sys.sysWrite(fd, data.data, data.length);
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

export function writeTextFile(path: string, data: string): number {
  let flags: number = sys.O_WRONLY + sys.O_CREAT + sys.O_TRUNC;
  let fd: number = sys.sysOpen(path, flags, 438);
  if (fd < 0) { return -1; }
  let wrote: number = sys.sysWrite(fd, std.toCString(data), std.strlen(data));
  sys.sysClose(fd);
  return wrote;
}

export function appendTextFile(path: string, data: string): number {
  let flags: number = sys.O_WRONLY + sys.O_CREAT + sys.O_APPEND;
  let fd: number = sys.sysOpen(path, flags, 438);
  if (fd < 0) { return -1; }
  let wrote: number = sys.sysWrite(fd, std.toCString(data), std.strlen(data));
  sys.sysClose(fd);
  return wrote;
}

export function exists(path: string): boolean {
  return sys.sysAccess(path, 0) == 0;
}
