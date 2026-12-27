// Bundled Linux syscall layer (std/sys).
//
// This module performs system calls directly through the `std.syscall`
// compiler intrinsic. There are no `extern "C"` declarations here and no
// libc wrappers: the standard library talks to the kernel itself. The
// intrinsic is lowered to the x86_64 `syscall` instruction by the runtime.
//
// Arguments and results use the kernel's integer convention: negative values
// in the range -4095..-1 are -errno codes. Helpers use i64 for exact syscall
// values and Pointer for addresses; ordinary `number` values are f64.

// Linux x86_64 syscall numbers.
export const SYS_READ: i64 = 0;
export const SYS_WRITE: i64 = 1;
export const SYS_OPEN: i64 = 2;
export const SYS_CLOSE: i64 = 3;
export const SYS_FSTAT: i64 = 5;
export const SYS_LSEEK: i64 = 8;
export const SYS_MMAP: i64 = 9;
export const SYS_MUNMAP: i64 = 11;
export const SYS_BRK: i64 = 12;
export const SYS_ACCESS: i64 = 21;
export const SYS_UNLINK: i64 = 87;
export const SYS_NANOSLEEP: i64 = 35;
export const SYS_GETPID: i64 = 39;
export const SYS_SOCKET: i64 = 41;
export const SYS_CONNECT: i64 = 42;
export const SYS_ACCEPT: i64 = 43;
export const SYS_SENDTO: i64 = 44;
export const SYS_RECVFROM: i64 = 45;
export const SYS_BIND: i64 = 49;
export const SYS_LISTEN: i64 = 50;
export const SYS_SETSOCKOPT: i64 = 54;
export const SYS_GETSOCKOPT: i64 = 55;
export const SYS_FORK: i64 = 57;
export const SYS_EXECVE: i64 = 59;
export const SYS_EXIT: i64 = 60;
export const SYS_WAIT4: i64 = 61;
export const SYS_CLOCK_GETTIME: i64 = 228;
export const SYS_EXIT_GROUP: i64 = 231;
export const SYS_OPENAT: i64 = 257;
export const SYS_PIPE2: i64 = 293;

// Flags and constants used by the std modules.
export const O_RDONLY: i64 = 0;
export const O_WRONLY: i64 = 1;
export const O_RDWR: i64 = 2;
export const O_CREAT: i64 = 64;
export const O_TRUNC: i64 = 512;
export const O_APPEND: i64 = 1024;
export const SEEK_SET: i64 = 0;
export const SEEK_CUR: i64 = 1;
export const SEEK_END: i64 = 2;
export const PROT_READ: i64 = 1;
export const PROT_WRITE: i64 = 2;
export const MAP_PRIVATE: i64 = 2;
export const MAP_ANONYMOUS: i64 = 32;
export const CLOCK_MONOTONIC: i64 = 1;
export const AF_INET: i64 = 2;
export const SOCK_STREAM: i64 = 1;
export const SOL_SOCKET: i64 = 1;
export const SO_REUSEADDR: i64 = 2;

// Raw six-argument system call. `nr` is the Linux syscall number; unused
// arguments must be passed as 0.
export function sysCall(nr: i64, a1: i64, a2: i64, a3: i64, a4: i64, a5: i64, a6: i64): i64 {
  return std.syscall(nr, a1, a2, a3, a4, a5, a6);
}

export function sysRead(fd: i64, buffer: Pointer, count: i64): i64 {
  return std.syscall(SYS_READ, fd, std.ptrToNum(buffer), count, 0, 0, 0);
}

export function sysWrite(fd: i64, buffer: Pointer, count: i64): i64 {
  return std.syscall(SYS_WRITE, fd, std.ptrToNum(buffer), count, 0, 0, 0);
}

export function sysOpen(path: string, flags: i64, mode: i64): i64 {
  return std.syscall(SYS_OPEN, std.ptrToNum(std.toCString(path)), flags, mode, 0, 0, 0);
}

export function sysClose(fd: i64): i64 {
  return std.syscall(SYS_CLOSE, fd, 0, 0, 0, 0, 0);
}

export function sysLseek(fd: i64, offset: i64, whence: i64): i64 {
  return std.syscall(SYS_LSEEK, fd, offset, whence, 0, 0, 0);
}

export function sysAccess(path: string, mode: i64): i64 {
  return std.syscall(SYS_ACCESS, std.ptrToNum(std.toCString(path)), mode, 0, 0, 0, 0);
}

export function sysUnlink(path: string): i64 {
  return std.syscall(SYS_UNLINK, std.ptrToNum(std.toCString(path)), 0, 0, 0, 0, 0);
}

// Anonymous private read/write mapping. The kernel rounds the length up to a
// page; munmap with the same requested length is valid.
export function sysMmap(length: i64): Pointer {
  return std.numToPtr(std.syscall(SYS_MMAP, 0, length, PROT_READ + PROT_WRITE, MAP_PRIVATE + MAP_ANONYMOUS, -1, 0));
}

export function sysMunmap(ptr: Pointer, length: i64): i64 {
  return std.syscall(SYS_MUNMAP, std.ptrToNum(ptr), length, 0, 0, 0, 0);
}

export function sysNanosleep(request: Pointer, remaining: Pointer): i64 {
  return std.syscall(SYS_NANOSLEEP, std.ptrToNum(request), std.ptrToNum(remaining), 0, 0, 0, 0);
}

export function sysGetpid(): i64 {
  return std.syscall(SYS_GETPID, 0, 0, 0, 0, 0, 0);
}

export function sysFork(): i64 {
  return std.syscall(SYS_FORK, 0, 0, 0, 0, 0, 0);
}

export function sysExit(code: i64): void {
  std.syscall(SYS_EXIT_GROUP, code, 0, 0, 0, 0, 0);
}

export function sysWait4(pid: i64, status: Pointer, options: i64, rusage: Pointer): i64 {
  return std.syscall(SYS_WAIT4, pid, std.ptrToNum(status), options, std.ptrToNum(rusage), 0, 0);
}

export function sysPipe2(fds: Pointer, flags: i64): i64 {
  return std.syscall(SYS_PIPE2, std.ptrToNum(fds), flags, 0, 0, 0, 0);
}

export function sysClockGettime(clockId: i64, timespec: Pointer): i64 {
  return std.syscall(SYS_CLOCK_GETTIME, clockId, std.ptrToNum(timespec), 0, 0, 0, 0);
}

export function sysSocket(domain: i64, type: i64, protocol: i64): i64 {
  return std.syscall(SYS_SOCKET, domain, type, protocol, 0, 0, 0);
}

export function sysConnect(fd: i64, address: Pointer, length: i64): i64 {
  return std.syscall(SYS_CONNECT, fd, std.ptrToNum(address), length, 0, 0, 0);
}

export function sysBind(fd: i64, address: Pointer, length: i64): i64 {
  return std.syscall(SYS_BIND, fd, std.ptrToNum(address), length, 0, 0, 0);
}

export function sysListen(fd: i64, backlog: i64): i64 {
  return std.syscall(SYS_LISTEN, fd, backlog, 0, 0, 0, 0);
}

export function sysAccept(fd: i64): i64 {
  return std.syscall(SYS_ACCEPT, fd, 0, 0, 0, 0, 0);
}

export function sysSend(fd: i64, buffer: Pointer, length: i64, flags: i64): i64 {
  return std.syscall(SYS_SENDTO, fd, std.ptrToNum(buffer), length, flags, 0, 0);
}

export function sysRecv(fd: i64, buffer: Pointer, length: i64, flags: i64): i64 {
  return std.syscall(SYS_RECVFROM, fd, std.ptrToNum(buffer), length, flags, 0, 0);
}

export function sysSetsockopt(fd: i64, level: i64, option: i64, value: Pointer, length: i64): i64 {
  return std.syscall(SYS_SETSOCKOPT, fd, level, option, std.ptrToNum(value), length, 0);
}

// Build a 16-byte `struct sockaddr_in` in anonymous memory. `port` and `addr`
// are host-order integers; the fields are stored in network byte order.
export function sysSockaddrIn(port: i64, addr: i64): Pointer {
  let out: Pointer = sysMmap(16);
  if (std.ptrToNum(out) < 0) { return out; }
  std.store16(out, AF_INET);
  std.store16(std.ptrAdd(out, 2), ((port % 256) * 256) + ((port / 256) % 256));
  std.store32(std.ptrAdd(out, 4), ((addr % 256) * 16777216) + (((addr / 256) % 256) * 65536) + (((addr / 65536) % 256) * 256) + ((addr / 16777216) % 256));
  return out;
}
