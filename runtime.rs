// Nexa native runtime.
//
// This file is compiled as a Rust `staticlib` and linked into every Nexa
// program by the driver. It is deliberately dependency-free at the crate
// level: the only foreign functions it uses are the libc entry points the
// standard modules already rely on. All exported symbols use the C ABI so
// Cranelift-generated code can call them directly.

#![allow(clippy::missing_safety_doc)]

use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

// ---------------------------------------------------------------------------
// libc bindings
// ---------------------------------------------------------------------------

type CChar = i8;
type CInt = i32;
type CUint = u32;
type CLong = i64;
type CSsize = i64;
type CSize = usize;

#[repr(C)]
struct CTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[repr(C)]
struct CSockaddr {
    sa_family: u16,
    sa_data: [CChar; 14],
}

#[repr(C)]
struct CSockaddrIn {
    sin_family: u16,
    sin_port: u16,
    sin_addr: u32,
    sin_zero: [u8; 8],
}

#[repr(C)]
struct CFile {
    _private: [u8; 0],
}

extern "C" {
    fn malloc(size: CSize) -> *mut u8;
    fn calloc(count: CSize, size: CSize) -> *mut u8;
    fn free(ptr: *mut u8);
    fn fopen(path: *const CChar, mode: *const CChar) -> *mut CFile;
    fn fclose(file: *mut CFile) -> CInt;
    fn fseek(file: *mut CFile, offset: CLong, whence: CInt) -> CInt;
    fn ftell(file: *mut CFile) -> CLong;
    fn fread(ptr: *mut u8, size: CSize, count: CSize, file: *mut CFile) -> CSize;
    fn fwrite(ptr: *const u8, size: CSize, count: CSize, file: *mut CFile) -> CSize;
    fn ferror(file: *mut CFile) -> CInt;
    fn fflush(file: *mut CFile) -> CInt;
    fn fputc(c: CInt, file: *mut CFile) -> CInt;
    fn printf(fmt: *const CChar, ...) -> CInt;
    static mut stdout: *mut CFile;
    static mut stderr: *mut CFile;
    fn access(path: *const CChar, mode: CInt) -> CInt;
    fn clock_gettime(clock_id: CInt, tp: *mut CTimespec) -> CInt;
    fn strtod(s: *const CChar, end: *mut *mut CChar) -> f64;
    fn memcmp(a: *const u8, b: *const u8, n: CSize) -> CInt;
    fn fork() -> CInt;
    fn execvp(file: *const CChar, argv: *const *const CChar) -> CInt;
    fn pipe(fds: *mut CInt) -> CInt;
    fn waitpid(pid: CInt, status: *mut CInt, options: CInt) -> CInt;
    fn _exit(code: CInt) -> !;
    fn socket(domain: CInt, ty: CInt, protocol: CInt) -> CInt;
    fn setsockopt(fd: CInt, level: CInt, option: CInt, value: *const u8, len: u32) -> CInt;
    fn bind(fd: CInt, addr: *const CSockaddr, len: u32) -> CInt;
    fn listen(fd: CInt, backlog: CInt) -> CInt;
    fn accept(fd: CInt, addr: *mut CSockaddr, len: *mut u32) -> CInt;
    fn recv(fd: CInt, buf: *mut u8, n: CSize, flags: CInt) -> CSsize;
    fn send(fd: CInt, buf: *const u8, n: CSize, flags: CInt) -> CSsize;
    fn close(fd: CInt) -> CInt;
}

const SEEK_END: CInt = 2;
const SEEK_SET: CInt = 0;
const F_OK: CInt = 0;
const CLOCK_MONOTONIC: CInt = 1;
const AF_INET: u16 = 2;

// ---------------------------------------------------------------------------
// Allocation-failure injection used by the test suite
// ---------------------------------------------------------------------------

static TEST_ALLOC_FAIL_COUNTDOWN: AtomicI64 = AtomicI64::new(-1);

#[no_mangle]
pub extern "C" fn nexa_test_fail_alloc_after(successful_allocations: i64) {
    TEST_ALLOC_FAIL_COUNTDOWN.store(successful_allocations, Ordering::SeqCst);
}

fn should_fail_alloc() -> bool {
    loop {
        let current = TEST_ALLOC_FAIL_COUNTDOWN.load(Ordering::SeqCst);
        if current < 0 {
            return false;
        }
        if current == 0 {
            // Match the C runtime: a failure disarms the injector.
            if TEST_ALLOC_FAIL_COUNTDOWN
                .compare_exchange(0, -1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
            continue;
        }
        if TEST_ALLOC_FAIL_COUNTDOWN
            .compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return false;
        }
    }
}

fn out_of_memory(allocation: &str) -> ! {
    eprintln!("nexa: out of memory allocating {allocation}");
    std::io::stderr().flush().ok();
    unsafe { _exit(70) }
}

// ---------------------------------------------------------------------------
// Reference-counted allocations
// ---------------------------------------------------------------------------
//
// Layout (identical to the previous C runtime): an 8-byte reference count and
// an 8-byte kind tag precede the payload. The registry is always maintained:
// it turns a stale/double release into a clear diagnostic instead of relying
// on allocator behaviour, and the extra pointer only affects debug visibility.

pub const NEXA_RC_ENV: u64 = 1;
pub const NEXA_RC_CELL: u64 = 2;
pub const NEXA_RC_CELL_RC: u64 = 3;
pub const NEXA_RC_STRING: u64 = 4;
pub const NEXA_RC_ARRAY: u64 = 5;
pub const NEXA_RC_CLASS: u64 = 6;
pub const NEXA_RC_CLOSURE: u64 = 7;

#[repr(C)]
struct RcHeader {
    references: u64,
    kind: u64,
    // Kind-specific metadata. Classes use it as a bitmask of eight-byte field
    // slots that own a nested reference-counted value.
    aux: u64,
    debug_next: *mut RcHeader,
}

static LIVE_HEADERS: Mutex<Option<HashSet<usize>>> = Mutex::new(None);
static LIVE_ENV_COUNT: AtomicI64 = AtomicI64::new(0);
static LIVE_CELL_COUNT: AtomicI64 = AtomicI64::new(0);
static LIVE_STRING_COUNT: AtomicI64 = AtomicI64::new(0);
static LIVE_ARRAY_COUNT: AtomicI64 = AtomicI64::new(0);
static LIVE_CLASS_COUNT: AtomicI64 = AtomicI64::new(0);

fn registry() -> std::sync::MutexGuard<'static, Option<HashSet<usize>>> {
    LIVE_HEADERS.lock().unwrap_or_else(|e| e.into_inner())
}

fn register_header(header: *mut RcHeader) {
    registry()
        .get_or_insert_with(HashSet::new)
        .insert(header as usize);
}

fn unregister_header(header: *mut RcHeader) {
    registry()
        .get_or_insert_with(HashSet::new)
        .remove(&(header as usize));
}

fn is_registered(header: *mut RcHeader) -> bool {
    registry()
        .as_ref()
        .is_some_and(|set| set.contains(&(header as usize)))
}

#[inline]
fn is_static_string(ptr: i64) -> bool {
    (ptr & STATIC_STRING_TAG) == STATIC_STRING_TAG
}

fn rc_header(ptr: i64) -> *mut RcHeader {
    if ptr == 0 || is_static_string(ptr) {
        return std::ptr::null_mut();
    }
    // Strings carry their tag in the high bits of the pointer. Mask the tag
    // back off before locating the reference-count header. A heap string also
    // stores its byte length in an eight-byte prefix between the RC header and
    // the first data byte, so step back over that prefix too.
    let mut raw = (ptr & TAG_MASK) as *mut u8;
    if (ptr & STRING_TAG) == STRING_TAG {
        raw = raw.wrapping_sub(std::mem::size_of::<i64>());
    }
    let header = (raw as *mut RcHeader).wrapping_sub(1);
    if !is_registered(header) {
        eprintln!(
            "nexa: invalid or already-released Nexa RC pointer ({ptr:#018x}, header {header:p})"
        );
        std::io::stderr().flush().ok();
        unsafe { _exit(134) }
    }
    header
}

fn rc_alloc(size: usize, kind: u64, aux: u64) -> *mut u8 {
    if should_fail_alloc() {
        return std::ptr::null_mut();
    }
    let header = unsafe { calloc(1, std::mem::size_of::<RcHeader>() + size) } as *mut RcHeader;
    if header.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        (*header).references = 1;
        (*header).kind = kind;
        (*header).aux = aux;
        (*header).debug_next = std::ptr::null_mut();
    }
    register_header(header);
    unsafe { (header as *mut u8).add(std::mem::size_of::<RcHeader>()) }
}

#[no_mangle]
pub extern "C" fn nexa_free(ptr: i64) {
    if ptr == 0 {
        return;
    }
    unsafe { free(ptr as *mut u8) }
}

#[no_mangle]
pub extern "C" fn nexa_rc_inc(ptr: i64) {
    let header = rc_header(ptr);
    if header.is_null() {
        return;
    }
    unsafe {
        assert!(
            (*header).references > 0,
            "incrementing a dead Nexa RC allocation"
        );
        assert!(
            (*header).references < u64::MAX,
            "Nexa RC count overflow"
        );
        (*header).references += 1;
    }
}

#[no_mangle]
pub extern "C" fn nexa_rc_dec(ptr: i64) {
    let header = rc_header(ptr);
    if header.is_null() {
        return;
    }
    let (kind, aux, references) = unsafe {
        assert!(
            (*header).references > 0,
            "decrementing a dead Nexa RC allocation"
        );
        (*header).references -= 1;
        ((*header).kind, (*header).aux, (*header).references)
    };
    if references != 0 {
        return;
    }
    match kind {
        NEXA_RC_ENV => {
            LIVE_ENV_COUNT.fetch_sub(1, Ordering::SeqCst);
            // Drop the RC children stored in capture slots. Mutable captures
            // hold a cell (always RC); immutable captures hold the value
            // directly and are only flagged when that value is itself RC.
            #[repr(C)]
            struct Env {
                slot_count: i64,
                drop_mask: i64,
                // slots follow
            }
            let env = ptr as *const Env;
            let (slot_count, drop_mask) = unsafe { ((*env).slot_count, (*env).drop_mask) };
            let slots = unsafe { (env as *const i64).add(2) };
            for i in 0..slot_count {
                if drop_mask & (1i64 << i) != 0 {
                    let child = unsafe { *slots.add(i as usize) };
                    nexa_rc_dec(child);
                }
            }
        }
        NEXA_RC_CELL => {
            LIVE_CELL_COUNT.fetch_sub(1, Ordering::SeqCst);
        }
        NEXA_RC_CELL_RC => {
            LIVE_CELL_COUNT.fetch_sub(1, Ordering::SeqCst);
            let value = unsafe { *(ptr as *const i64) };
            nexa_rc_dec(value);
        }
        NEXA_RC_STRING => {
            LIVE_STRING_COUNT.fetch_sub(1, Ordering::SeqCst);
        }
        NEXA_RC_ARRAY => {
            LIVE_ARRAY_COUNT.fetch_sub(1, Ordering::SeqCst);
        }
        NEXA_RC_CLASS => {
            LIVE_CLASS_COUNT.fetch_sub(1, Ordering::SeqCst);
            // `aux` has one bit per eight-byte field slot. Only fields whose
            // static type owns a reference-counted value are flagged, and
            // eight-byte-aligned fields always land on an exact slot.
            for slot in 0..64 {
                if aux & (1u64 << slot) != 0 {
                    let child = unsafe { *((ptr as *const i64).add(slot)) };
                    nexa_rc_dec(child);
                }
            }
        }
        NEXA_RC_CLOSURE => {
            // A closure owns one reference to its environment.
            let env = unsafe { *((ptr as *const i64).add(1)) };
            nexa_rc_dec(env);
        }
        _ => {}
    }
    unregister_header(header);
    unsafe { free(header as *mut u8) }
}

#[no_mangle]
pub extern "C" fn nexa_live_closure_envs() -> i64 {
    LIVE_ENV_COUNT.load(Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn nexa_live_capture_cells() -> i64 {
    LIVE_CELL_COUNT.load(Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn nexa_live_strings() -> i64 {
    LIVE_STRING_COUNT.load(Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn nexa_live_arrays() -> i64 {
    LIVE_ARRAY_COUNT.load(Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn nexa_live_classes() -> i64 {
    LIVE_CLASS_COUNT.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// Raw syscall entry point
// ---------------------------------------------------------------------------
//
// The language exposes `std.syscall(nr, a1..a6)` as a compiler intrinsic so the
// standard library can perform Linux system calls without declaring any native
// C interface. On x86_64 the kernel ABI uses rax for the number and
// rdi/rsi/rdx/r10/r8/r9 for the arguments; rcx and r11 are clobbered.
#[no_mangle]
pub extern "C" fn nexa_syscall6(nr: i64, a1: i64, a2: i64, a3: i64, a4: i64, a5: i64, a6: i64) -> i64 {
    // Printing goes through libc stdio, which buffers when stdout is a pipe or
    // file. A process-terminating syscall (exit = 60, exit_group = 231) would
    // otherwise discard anything still buffered -- notably a forked child's
    // output. Flush before handing control to the kernel.
    #[cfg(target_arch = "x86_64")]
    if nr == 60 || nr == 231 {
        unsafe { fflush(std::ptr::null_mut()) };
    }
    #[cfg(target_arch = "x86_64")]
    {
        let result: i64;
        unsafe {
            std::arch::asm!(
                "syscall",
                inlateout("rax") nr => result,
                in("rdi") a1,
                in("rsi") a2,
                in("rdx") a3,
                in("r10") a4,
                in("r8") a5,
                in("r9") a6,
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        result
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (nr, a1, a2, a3, a4, a5, a6);
        -38 // ENOSYS
    }
}

// ---------------------------------------------------------------------------
// Time
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn nexa_time_now_ms() -> i64 {
    let mut ts = CTimespec { tv_sec: 0, tv_nsec: 0 };
    let rc = unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 {
        return -1;
    }
    ts.tv_sec * 1000 + ts.tv_nsec / 1_000_000
}

// ---------------------------------------------------------------------------
// Filesystem helpers
// ---------------------------------------------------------------------------

unsafe fn path_from_tagged(path_ptr: i64) -> *const CChar {
    (path_ptr & TAG_MASK) as *const CChar
}

#[no_mangle]
pub extern "C" fn nexa_fs_read_file(path_ptr: i64) -> i64 {
    let path = unsafe { path_from_tagged(path_ptr) };
    let mode = b"rb\0";
    let f = unsafe { fopen(path, mode.as_ptr() as *const CChar) };
    if f.is_null() {
        return 0;
    }
    if unsafe { fseek(f, 0, SEEK_END) } != 0 {
        unsafe { fclose(f) };
        return 0;
    }
    let size = unsafe { ftell(f) };
    if size < 0 || unsafe { fseek(f, 0, SEEK_SET) } != 0 {
        unsafe { fclose(f) };
        return 0;
    }
    let buf = unsafe { malloc(size as usize + 1) };
    if buf.is_null() {
        unsafe { fclose(f) };
        return 0;
    }
    let got = unsafe { fread(buf, 1, size as usize, f) };
    unsafe {
        fclose(f);
        *buf.add(got) = 0;
    }
    buf as i64
}

#[no_mangle]
pub extern "C" fn nexa_fs_read_file_len(path_ptr: i64) -> i64 {
    let path = unsafe { path_from_tagged(path_ptr) };
    let f = unsafe { fopen(path, b"rb\0".as_ptr() as *const CChar) };
    if f.is_null() {
        return -1;
    }
    if unsafe { fseek(f, 0, SEEK_END) } != 0 {
        unsafe { fclose(f) };
        return -1;
    }
    let size = unsafe { ftell(f) };
    unsafe { fclose(f) };
    if size < 0 { -1 } else { size }
}

#[no_mangle]
pub extern "C" fn nexa_fs_write_file(
    path_ptr: i64,
    data_ptr: i64,
    len: i64,
    append: i64,
) -> i64 {
    let path = unsafe { path_from_tagged(path_ptr) };
    let data = (data_ptr & TAG_MASK) as *const u8;
    let mode: &[u8] = if append != 0 { b"ab\0" } else { b"wb\0" };
    let f = unsafe { fopen(path, mode.as_ptr() as *const CChar) };
    if f.is_null() {
        return -1;
    }
    let wrote = unsafe { fwrite(data, 1, len.max(0) as usize, f) };
    let failed = unsafe { ferror(f) } != 0;
    unsafe { fclose(f) };
    if failed || wrote != len.max(0) as usize {
        -1
    } else {
        wrote as i64
    }
}

#[no_mangle]
pub extern "C" fn nexa_fs_exists(path_ptr: i64) -> i64 {
    let path = unsafe { path_from_tagged(path_ptr) };
    if unsafe { access(path, F_OK) } == 0 { 1 } else { 0 }
}

// ---------------------------------------------------------------------------
// Nexa strings
// ---------------------------------------------------------------------------

// Two tag bits are reserved above the userspace address range:
//   - STRING_TAG marks a heap-allocated, reference-counted Nexa string.
//   - STATIC_STRING_TAG marks an immutable compile-time literal. Shared
//     retain/release operations treat static strings as immortal, so literal
//     values can be freely copied and dropped without allocating.
const TAG_MASK: i64 = 0x3FFF_FFFF_FFFF_FFFF;
const STRING_TAG: i64 = i64::MIN;
const STATIC_STRING_TAG: i64 = i64::MIN | (1i64 << 62);

#[inline]
unsafe fn str_data(tagged: i64) -> *const u8 {
    (tagged & TAG_MASK) as *const u8
}

#[inline]
unsafe fn str_len(tagged: i64) -> usize {
    *((str_data(tagged) as *const i64).sub(1)) as usize
}

unsafe fn alloc_string(bytes: &[u8]) -> i64 {
    let buf = rc_alloc(
        std::mem::size_of::<i64>() + bytes.len() + 1,
        NEXA_RC_STRING,
        0,
    ) as *mut i64;
    if buf.is_null() {
        return 0;
    }
    LIVE_STRING_COUNT.fetch_add(1, Ordering::SeqCst);
    *buf = bytes.len() as i64;
    let out = (buf as *mut u8).add(std::mem::size_of::<i64>());
    if !bytes.is_empty() {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
    }
    *out.add(bytes.len()) = 0;
    out as i64
}

#[no_mangle]
pub extern "C" fn nexa_concat_str(a: i64, b: i64) -> i64 {
    unsafe {
        let left = str_data(a);
        let right = str_data(b);
        let left_len = str_len(a);
        let right_len = str_len(b);
        let buf = rc_alloc(
            std::mem::size_of::<i64>() + left_len + right_len + 1,
            NEXA_RC_STRING,
            0,
        ) as *mut i64;
        if buf.is_null() {
            return 0;
        }
        LIVE_STRING_COUNT.fetch_add(1, Ordering::SeqCst);
        *buf = (left_len + right_len) as i64;
        let out = (buf as *mut u8).add(std::mem::size_of::<i64>());
        if left_len > 0 {
            std::ptr::copy_nonoverlapping(left, out, left_len);
        }
        if right_len > 0 {
            std::ptr::copy_nonoverlapping(right, out.add(left_len), right_len);
        }
        *out.add(left_len + right_len) = 0;
        (out as i64) | STRING_TAG
    }
}

#[no_mangle]
pub extern "C" fn nexa_from_cstring(src_ptr: i64, n: i64) -> i64 {
    let src = (src_ptr & TAG_MASK) as *const u8;
    let len = n.max(0) as usize;
    unsafe {
        let bytes = std::slice::from_raw_parts(src, len);
        alloc_string(bytes)
    }
}

/// Convert a NUL-terminated C string returned by an extern "C" function into
/// an owned Nexa string. The bytes are copied, so the result does not alias
/// C-owned storage and is safe to drop with the normal reference-counted path.
#[no_mangle]
pub extern "C" fn nexa_string_from_cstr(src_ptr: i64) -> i64 {
    if src_ptr == 0 {
        return 0;
    }
    let src = (src_ptr & TAG_MASK) as *const u8;
    unsafe {
        let mut len = 0usize;
        while *src.add(len) != 0 {
            len += 1;
        }
        let string = alloc_string(std::slice::from_raw_parts(src, len));
        if string == 0 {
            0
        } else {
            string | STRING_TAG
        }
    }
}

#[no_mangle]
pub extern "C" fn nexa_str_eq(a: i64, b: i64) -> i64 {
    unsafe {
        let left = str_data(a);
        let right = str_data(b);
        let llen = str_len(a);
        let rlen = str_len(b);
        if llen != rlen {
            return 0;
        }
        if llen > 0 && memcmp(left, right, llen) != 0 {
            return 0;
        }
        1
    }
}

#[no_mangle]
pub extern "C" fn nexa_strlen(tagged: i64) -> i64 {
    unsafe { str_len(tagged) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_char_at(tagged: i64, index: i64) -> i64 {
    unsafe {
        let byte = *(str_data(tagged).add(index.max(0) as usize));
        alloc_string(&[byte]) | STRING_TAG
    }
}

#[no_mangle]
pub extern "C" fn nexa_str_free(tagged: i64) {
    // Kept for existing extern callers: releasing a string now goes through the
    // reference-counted path (and is a no-op for immortal literals).
    nexa_rc_dec(tagged)
}

// ---------------------------------------------------------------------------
// Closure environments, capture cells, and closure objects
// ---------------------------------------------------------------------------

#[repr(C)]
struct Env {
    slot_count: i64,
    // One bit per capture slot: set when dropping the environment must release
    // that slot (a mutable capture's cell, or an immutable RC value).
    drop_mask: i64,
}

#[no_mangle]
pub extern "C" fn nexa_env_new(slot_count: i64, drop_mask: i64) -> i64 {
    if !(0..=63).contains(&slot_count) {
        eprintln!(
            "nexa: invalid closure environment layout ({slot_count} capture slots)"
        );
        std::io::stderr().flush().ok();
        unsafe { _exit(70) }
    }
    let size = std::mem::size_of::<Env>() + slot_count as usize * std::mem::size_of::<i64>();
    let env = rc_alloc(size, NEXA_RC_ENV, 0);
    if env.is_null() {
        out_of_memory("closure environment");
    }
    unsafe {
        let header = env as *mut Env;
        (*header).slot_count = slot_count;
        (*header).drop_mask = drop_mask;
    }
    LIVE_ENV_COUNT.fetch_add(1, Ordering::SeqCst);
    env as i64
}

#[no_mangle]
pub extern "C" fn nexa_env_get(env: i64, slot: i64) -> i64 {
    unsafe {
        let slots = (env as *const i64).add(2);
        *slots.add(slot as usize)
    }
}

#[no_mangle]
pub extern "C" fn nexa_env_set(env: i64, slot: i64, value: i64) -> i64 {
    unsafe {
        let slots = (env as *mut i64).add(2);
        *slots.add(slot as usize) = value;
    }
    value
}

#[no_mangle]
pub extern "C" fn nexa_cell_new(value: i64, owns_rc: i64) -> i64 {
    let kind = if owns_rc != 0 { NEXA_RC_CELL_RC } else { NEXA_RC_CELL };
    let cell = rc_alloc(std::mem::size_of::<i64>(), kind, 0);
    if cell.is_null() {
        out_of_memory("mutable capture cell");
    }
    unsafe { *(cell as *mut i64) = value };
    LIVE_CELL_COUNT.fetch_add(1, Ordering::SeqCst);
    cell as i64
}

#[no_mangle]
pub extern "C" fn nexa_cell_get(cell: i64) -> i64 {
    unsafe { *(cell as *const i64) }
}

#[no_mangle]
pub extern "C" fn nexa_cell_set(cell: i64, value: i64) -> i64 {
    // The cell owns its value. Replacing it releases the previous reference;
    // callers pass an owned reference for the new value (retaining first when
    // the source was a borrow).
    let header = rc_header(cell);
    let owns = if header.is_null() {
        false
    } else {
        unsafe { (*header).kind == NEXA_RC_CELL_RC }
    };
    if owns {
        let old = unsafe { *(cell as *const i64) };
        nexa_rc_dec(old);
    }
    unsafe { *(cell as *mut i64) = value };
    value
}

#[repr(C)]
struct Closure {
    code_ptr: i64,
    env_ptr: i64,
}

type ClosureCode = unsafe extern "C" fn(i64) -> i64;

#[no_mangle]
pub extern "C" fn nexa_closure_new(code_ptr: i64, env_ptr: i64) -> i64 {
    let closure = rc_alloc(std::mem::size_of::<Closure>(), NEXA_RC_CLOSURE, 0);
    if closure.is_null() {
        nexa_rc_dec(env_ptr);
        out_of_memory("closure object");
    }
    let closure = closure as *mut Closure;
    unsafe {
        (*closure).code_ptr = code_ptr;
        (*closure).env_ptr = env_ptr;
    }
    closure as i64
}

#[no_mangle]
pub extern "C" fn nexa_closure_call(closure_ptr: i64) -> i64 {
    unsafe {
        let closure = &*(closure_ptr as *const Closure);
        let code: ClosureCode = std::mem::transmute(closure.code_ptr as usize);
        code(closure.env_ptr)
    }
}

// ---------------------------------------------------------------------------
// Classes and arrays
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn nexa_class_new(size: i64, rc_field_mask: i64) -> i64 {
    let ptr = rc_alloc(size.max(0) as usize, NEXA_RC_CLASS, rc_field_mask as u64);
    if ptr.is_null() {
        return 0;
    }
    LIVE_CLASS_COUNT.fetch_add(1, Ordering::SeqCst);
    ptr as i64
}

#[no_mangle]
pub extern "C" fn nexa_array_new(length: i64) -> i64 {
    let size = (length.max(0) as usize + 1) * std::mem::size_of::<i64>();
    let buf = rc_alloc(size, NEXA_RC_ARRAY, 0) as *mut i64;
    if buf.is_null() {
        return 0;
    }
    LIVE_ARRAY_COUNT.fetch_add(1, Ordering::SeqCst);
    unsafe {
        *buf = length;
    }
    // The array pointer addresses the length slot; elements start one slot
    // later. Keeping the pointer at the payload start means the shared RC
    // header lookup works uniformly for arrays and other untagged values.
    buf as i64
}

#[no_mangle]
pub extern "C" fn nexa_array_get(array: i64, index: i64) -> i64 {
    unsafe { *((array as *const i64).add(1 + index as usize)) }
}

#[no_mangle]
pub extern "C" fn nexa_array_set(array: i64, index: i64, value: i64) -> i64 {
    unsafe { *((array as *mut i64).add(1 + index as usize)) = value };
    value
}

#[no_mangle]
pub extern "C" fn nexa_array_get_f32(array: i64, index: i64) -> i64 {
    unsafe { *((array as *const i32).add(2 + index as usize)) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_array_set_f32(array: i64, index: i64, value: i64) -> i64 {
    unsafe { *((array as *mut i32).add(2 + index as usize)) = value as i32 };
    value
}

// ---------------------------------------------------------------------------
// Printing and stdin
// ---------------------------------------------------------------------------

// Printing goes through the C stdio stream (not Rust's stdout lock) so output
// from Nexa and from user `extern "C"` calls such as `puts`/`printf` shares one
// buffer and therefore preserves program order.
#[no_mangle]
pub extern "C" fn nexa_print_bool(x: i64) -> i64 {
    unsafe {
        let text: &[u8] = if x != 0 { b"true\0" } else { b"false\0" };
        printf(b"%s\n\0".as_ptr() as *const CChar, text.as_ptr() as *const CChar);
    }
    x
}

#[no_mangle]
pub extern "C" fn nexa_print_i64(x: i64) -> i64 {
    unsafe { printf(b"%lld\n\0".as_ptr() as *const CChar, x as CLong) };
    x
}

#[no_mangle]
pub extern "C" fn nexa_print_cstr(tagged: i64) -> i64 {
    unsafe {
        let out = stdout;
        fwrite(str_data(tagged), 1, str_len(tagged), out);
        fputc(b'\n' as CInt, out);
    }
    0
}

#[no_mangle]
pub extern "C" fn nexa_print_f64(x: f64) -> i64 {
    unsafe { printf(b"%.15g\n\0".as_ptr() as *const CChar, x) };
    0
}

#[no_mangle]
pub extern "C" fn nexa_print_f32(x: f32) -> i64 {
    unsafe { printf(b"%g\n\0".as_ptr() as *const CChar, x as f64) };
    0
}

#[no_mangle]
pub extern "C" fn nexa_stdin_line() -> i64 {
    use std::io::BufRead;
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    unsafe { alloc_string(line.as_bytes()) | STRING_TAG }
}

#[no_mangle]
pub extern "C" fn nexa_std_parse_number(tagged: i64) -> i64 {
    let text = unsafe { std::slice::from_raw_parts(str_data(tagged), str_len(tagged)) };
    let text = String::from_utf8_lossy(text);
    match text.trim().parse::<f64>() {
        Ok(value) => value as i64,
        Err(_) => {
            eprintln!(
                "nexa runtime error: std.parseNumber failed to parse \"{text}\" as a number"
            );
            std::io::stderr().flush().ok();
            unsafe { _exit(1) }
        }
    }
}

// ---------------------------------------------------------------------------
// Networking helpers (IPv4)
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn nexa_net_sockaddr_in(port: i64, addr: i64) -> i64 {
    let sa = unsafe { malloc(std::mem::size_of::<CSockaddrIn>()) as *mut CSockaddrIn };
    if sa.is_null() {
        return 0;
    }
    unsafe {
        (*sa).sin_family = AF_INET;
        (*sa).sin_port = (port as u16).to_be();
        (*sa).sin_addr = (addr as u32).to_be();
        (*sa).sin_zero = [0; 8];
    }
    sa as i64
}

#[no_mangle]
pub extern "C" fn nexa_net_socket(domain: i64, ctype: i64, protocol: i64) -> i64 {
    unsafe { socket(domain as CInt, ctype as CInt, protocol as CInt) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_net_setsockopt(
    fd: i64,
    level: i64,
    option: i64,
    value: i64,
    length: i64,
) -> i64 {
    unsafe {
        setsockopt(
            fd as CInt,
            level as CInt,
            option as CInt,
            value as *const u8,
            length as u32,
        ) as i64
    }
}

#[no_mangle]
pub extern "C" fn nexa_net_bind(fd: i64, addr: i64, len: i64) -> i64 {
    unsafe { bind(fd as CInt, addr as *const CSockaddr, len as u32) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_net_listen(fd: i64, backlog: i64) -> i64 {
    unsafe { listen(fd as CInt, backlog as CInt) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_net_accept(fd: i64) -> i64 {
    unsafe { accept(fd as CInt, std::ptr::null_mut(), std::ptr::null_mut()) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_net_recv(fd: i64, buf: i64, n: i64, flags: i64) -> i64 {
    unsafe { recv(fd as CInt, buf as *mut u8, n.max(0) as usize, flags as CInt) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_net_send(fd: i64, buf: i64, n: i64, flags: i64) -> i64 {
    unsafe { send(fd as CInt, buf as *const u8, n.max(0) as usize, flags as CInt) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_net_close(fd: i64) -> i64 {
    unsafe { close(fd as CInt) as i64 }
}

// ---------------------------------------------------------------------------
// Process helpers
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn nexa_process_fork() -> i64 {
    unsafe { fork() as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_process_exec1(path: i64) -> i64 {
    let p = path as *const CChar;
    let argv = [p, std::ptr::null()];
    unsafe { execvp(p, argv.as_ptr()) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_process_exec2(path: i64, arg1: i64) -> i64 {
    let p = path as *const CChar;
    let a = arg1 as *const CChar;
    let argv = [p, a, std::ptr::null()];
    unsafe { execvp(p, argv.as_ptr()) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_process_pipe() -> i64 {
    let fds = unsafe { malloc(std::mem::size_of::<CInt>() * 2) as *mut CInt };
    if fds.is_null() {
        return 0;
    }
    if unsafe { pipe(fds) } != 0 {
        unsafe { free(fds as *mut u8) };
        return 0;
    }
    fds as i64
}

#[no_mangle]
pub extern "C" fn nexa_process_pipe_read(p: i64) -> i64 {
    unsafe { *(p as *const CInt) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_process_pipe_write(p: i64) -> i64 {
    unsafe { *((p as *const CInt).add(1)) as i64 }
}

#[no_mangle]
pub extern "C" fn nexa_process_wait(pid: i64) -> i64 {
    let mut status: CInt = 0;
    unsafe { waitpid(pid as CInt, &mut status, 0) };
    ((status >> 8) & 0xff) as i64
}

#[no_mangle]
pub extern "C" fn nexa_process_exit(code: i64) {
    // Flush both the C stdio streams and Rust's own buffers before _exit, so a
    // child process does not lose output that was written with either API.
    std::io::stdout().flush().ok();
    std::io::stderr().flush().ok();
    unsafe {
        fflush(std::ptr::null_mut());
        _exit(code as CInt)
    }
}
