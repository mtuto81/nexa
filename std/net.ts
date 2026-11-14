// Bundled stdlib module: network group (std/net).
//
// Every export is a thin wrapper over a raw Linux socket syscall (std/sys).
// There are no extern "C" declarations and no libc helpers here: socket,
// bind, listen, accept, send, recv, setsockopt, and close are issued
// directly. `sockaddrIn` builds a real 16-byte `struct sockaddr_in` in
// Nexa-managed memory, including network byte order.

import * as mem from "std/mem";
import * as sys from "std/sys";

export function sockaddrIn(port: number, addr: number): Pointer {
  let out: Pointer = mem.alloc(16);
  std.store16(out, sys.AF_INET);
  std.store16(std.ptrAdd(out, 2), ((port % 256) * 256) + ((port / 256) % 256));
  std.store32(std.ptrAdd(out, 4), ((addr % 256) * 16777216) + (((addr / 256) % 256) * 65536) + (((addr / 65536) % 256) * 256) + ((addr / 16777216) % 256));
  return out;
}

export function socket(domain: number, ctype: number, protocol: number): number {
  return sys.sysSocket(domain, ctype, protocol);
}

export function setSockOpt(fd: number, level: number, option: number, value: Pointer, length: number): number {
  return sys.sysSetsockopt(fd, level, option, value, length);
}

export function bind(fd: number, addr: Pointer, len: number): number {
  return sys.sysBind(fd, addr, len);
}

export function listen(fd: number, backlog: number): number {
  return sys.sysListen(fd, backlog);
}

export function accept(fd: number): number {
  return sys.sysAccept(fd);
}

export function recv(fd: number, buf: Pointer, n: number, flags: number): number {
  return sys.sysRecv(fd, buf, n, flags);
}

export function send(fd: number, buf: Pointer, n: number, flags: number): number {
  return sys.sysSend(fd, buf, n, flags);
}

export function close(fd: number): number {
  return sys.sysClose(fd);
}

export function connect(fd: number, addr: Pointer, len: number): number {
  return sys.sysConnect(fd, addr, len);
}
