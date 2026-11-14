// Bundled Linux syscall layer (std/sys).
//
// This module performs system calls directly through the `std.syscall`
// compiler intrinsic. There are no `extern "C"` declarations here and no
// libc wrappers: the standard library talks to the kernel itself. The
// intrinsic is lowered to the x86_64 `syscall` instruction by the runtime.
//
// Arguments and results use the kernel's integer convention: negative values
// in the range -4095..-1 are -errno codes. Every helper takes/returns numbers
// or pointers, so ordinary Nexa modules can build higher-level APIs on top.

// Linux x86_64 syscall numbers.
export const SYS_READ: number = 0;
export const SYS_WRITE: number = 1;
export const SYS_OPEN: number = 2;
export const SYS_CLOSE: number = 3;
export const SYS_FSTAT: number = 5;
export const SYS_LSEEK: number = 8;
export const SYS_MMAP: number = 9;
export const SYS_MUNMAP: number = 11;
export const SYS_BRK: number = 12;
export const SYS_ACCESS: number = 21;
export const SYS_NANOSLEEP: number = 35;
export const SYS_GETPID: number = 39;
export const SYS_SOCKET: number = 41;
export const SYS_CONNECT: number = 42;
export const SYS_ACCEPT: number = 43;
export const SYS_SENDTO: number = 44;
export const SYS_RECVFROM: number = 45;
export const SYS_BIND: number = 49;
export const SYS_LISTEN: number = 50;
export const SYS_SETSOCKOPT: number = 54;
export const SYS_GETSOCKOPT: number = 55;
export const SYS_FORK: number = 57;
export const SYS_EXECVE: number = 59;
export const SYS_EXIT: number = 60;
export const SYS_WAIT4: number = 61;
export const SYS_CLOCK_GETTIME: number = 228;
export const SYS_EXIT_GROUP: number = 231;
export const SYS_OPENAT: number = 257;
export const SYS_PIPE2: number = 293;

// Flags and constants used by the std modules.
export const O_RDONLY: number = 0;
export const O_WRONLY: number = 1;
export const O_RDWR: number = 2;
export const O_CREAT: number = 64;
export const O_TRUNC: number = 512;
export const O_APPEND: number = 1024;
export const SEEK_SET: number = 0;
export const SEEK_CUR: number = 1;
export const SEEK_END: number = 2;
export const PROT_READ: number = 1;
export const PROT_WRITE: number = 2;
export const MAP_PRIVATE: number = 2;
export const MAP_ANONYMOUS: number = 32;
export const CLOCK_MONOTONIC: number = 1;
export const AF_INET: number = 2;
export const SOCK_STREAM: number = 1;
export const SOL_SOCKET: number = 1;
export const SO_REUSEADDR: number = 2;

// Raw six-argument system call. `nr` is the Linux syscall number; unused
// arguments must be passed as 0.
export function sysCall(nr: number, a1: number, a2: number, a3: number, a4: number, a5: number, a6: number): number {
  return std.syscall(nr, a1, a2, a3, a4, a5, a6);
}

export function sysRead(fd: number, buffer: Pointer, count: number): number {
  return std.syscall(SYS_READ, fd, std.ptrToNum(buffer), count, 0, 0, 0);
}

export function sysWrite(fd: number, buffer: Pointer, count: number): number {
  return std.syscall(SYS_WRITE, fd, std.ptrToNum(buffer), count, 0, 0, 0);
}

export function sysOpen(path: string, flags: number, mode: number): number {
  return std.syscall(SYS_OPEN, std.ptrToNum(std.toCString(path)), flags, mode, 0, 0, 0);
}

export function sysClose(fd: number): number {
  return std.syscall(SYS_CLOSE, fd, 0, 0, 0, 0, 0);
}

export function sysLseek(fd: number, offset: number, whence: number): number {
  return std.syscall(SYS_LSEEK, fd, offset, whence, 0, 0, 0);
}

export function sysAccess(path: string, mode: number): number {
  return std.syscall(SYS_ACCESS, std.ptrToNum(std.toCString(path)), mode, 0, 0, 0, 0);
}

// Anonymous private read/write mapping. The kernel rounds the length up to a
// page; munmap with the same requested length is valid.
export function sysMmap(length: number): Pointer {
  return std.numToPtr(std.syscall(SYS_MMAP, 0, length, PROT_READ + PROT_WRITE, MAP_PRIVATE + MAP_ANONYMOUS, -1, 0));
}

export function sysMunmap(ptr: Pointer, length: number): number {
  return std.syscall(SYS_MUNMAP, std.ptrToNum(ptr), length, 0, 0, 0, 0);
}

export function sysNanosleep(request: Pointer, remaining: Pointer): number {
  return std.syscall(SYS_NANOSLEEP, std.ptrToNum(request), std.ptrToNum(remaining), 0, 0, 0, 0);
}

export function sysGetpid(): number {
  return std.syscall(SYS_GETPID, 0, 0, 0, 0, 0, 0);
}

export function sysFork(): number {
  return std.syscall(SYS_FORK, 0, 0, 0, 0, 0, 0);
}

export function sysExit(code: number): void {
  std.syscall(SYS_EXIT_GROUP, code, 0, 0, 0, 0, 0);
}

export function sysWait4(pid: number, status: Pointer, options: number, rusage: Pointer): number {
  return std.syscall(SYS_WAIT4, pid, std.ptrToNum(status), options, std.ptrToNum(rusage), 0, 0);
}

export function sysPipe2(fds: Pointer, flags: number): number {
  return std.syscall(SYS_PIPE2, std.ptrToNum(fds), flags, 0, 0, 0, 0);
}

export function sysClockGettime(clockId: number, timespec: Pointer): number {
  return std.syscall(SYS_CLOCK_GETTIME, clockId, std.ptrToNum(timespec), 0, 0, 0, 0);
}

export function sysSocket(domain: number, type: number, protocol: number): number {
  return std.syscall(SYS_SOCKET, domain, type, protocol, 0, 0, 0);
}

export function sysConnect(fd: number, address: Pointer, length: number): number {
  return std.syscall(SYS_CONNECT, fd, std.ptrToNum(address), length, 0, 0, 0);
}

export function sysBind(fd: number, address: Pointer, length: number): number {
  return std.syscall(SYS_BIND, fd, std.ptrToNum(address), length, 0, 0, 0);
}

export function sysListen(fd: number, backlog: number): number {
  return std.syscall(SYS_LISTEN, fd, backlog, 0, 0, 0, 0);
}

export function sysAccept(fd: number): number {
  return std.syscall(SYS_ACCEPT, fd, 0, 0, 0, 0, 0);
}

export function sysSend(fd: number, buffer: Pointer, length: number, flags: number): number {
  return std.syscall(SYS_SENDTO, fd, std.ptrToNum(buffer), length, flags, 0, 0);
}

export function sysRecv(fd: number, buffer: Pointer, length: number, flags: number): number {
  return std.syscall(SYS_RECVFROM, fd, std.ptrToNum(buffer), length, flags, 0, 0);
}

export function sysSetsockopt(fd: number, level: number, option: number, value: Pointer, length: number): number {
  return std.syscall(SYS_SETSOCKOPT, fd, level, option, std.ptrToNum(value), length, 0);
}

// Build a 16-byte `struct sockaddr_in` in anonymous memory. `port` and `addr`
// are host-order integers; the fields are stored in network byte order.
export function sysSockaddrIn(port: number, addr: number): Pointer {
  let out: Pointer = sysMmap(16);
  if (std.ptrToNum(out) < 0) { return out; }
  std.store16(out, AF_INET);
  std.store16(std.ptrAdd(out, 2), ((port % 256) * 256) + ((port / 256) % 256));
  std.store32(std.ptrAdd(out, 4), ((addr % 256) * 16777216) + (((addr / 256) % 256) * 65536) + (((addr / 65536) % 256) * 256) + ((addr / 16777216) % 256));
  return out;
}
