// Bundled stdlib module: network group (std/net).
//
// Every export is a thin wrapper over a raw Linux socket syscall (std/sys).
// There are no extern "C" declarations and no libc helpers here: socket,
// bind, listen, accept, send, recv, setsockopt, and close are issued
// directly. `sockaddrIn` builds a real 16-byte `struct sockaddr_in` in
// Nexa-managed memory, including network byte order.

import * as mem from "std/mem";
import * as sys from "std/sys";

export function sockaddrIn(port: i64, addr: i64): Pointer {
  let out: Pointer = mem.alloc(16);
  std.store16(out, sys.AF_INET);
  std.store16(std.ptrAdd(out, 2), ((port % 256) * 256) + ((port / 256) % 256));
  std.store32(std.ptrAdd(out, 4), ((addr % 256) * 16777216) + (((addr / 256) % 256) * 65536) + (((addr / 65536) % 256) * 256) + ((addr / 16777216) % 256));
  return out;
}

export function socket(domain: i64, ctype: i64, protocol: i64): i64 {
  return sys.sysSocket(domain, ctype, protocol);
}

export function setSockOpt(fd: i64, level: i64, option: i64, value: Pointer, length: i64): i64 {
  return sys.sysSetsockopt(fd, level, option, value, length);
}

export function bind(fd: i64, addr: Pointer, len: i64): i64 {
  return sys.sysBind(fd, addr, len);
}

export function listen(fd: i64, backlog: i64): i64 {
  return sys.sysListen(fd, backlog);
}

export function accept(fd: i64): i64 {
  return sys.sysAccept(fd);
}

export function recv(fd: i64, buf: Pointer, n: i64, flags: i64): i64 {
  return sys.sysRecv(fd, buf, n, flags);
}

export function send(fd: i64, buf: Pointer, n: i64, flags: i64): i64 {
  return sys.sysSend(fd, buf, n, flags);
}

export function close(fd: i64): i64 {
  return sys.sysClose(fd);
}

export function connect(fd: i64, addr: Pointer, len: i64): i64 {
  return sys.sysConnect(fd, addr, len);
}
