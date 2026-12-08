#![allow(non_camel_case_types, non_snake_case)]

use std::ffi::CStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::mem;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

extern "C" {
    fn malloc(size: usize) -> *mut u8;
    fn calloc(nmemb: usize, size: usize) -> *mut u8;
    fn free(ptr: *mut u8);
}

type c_char = i8;

const TAG: i64 = i64::MIN; // 0x8000_0000_0000_0000
fn untag(p: i64) -> *mut u8 { (p & i64::MAX) as *mut u8 }
fn tag_ptr(p: *mut u8) -> i64 { (p as i64) | TAG }

#[repr(C)]
pub struct NxClosure {
    pub code_ptr: i64,
    pub env_ptr: i64,
}
#[repr(C)]
pub struct NxRcHeader {
    pub references: u64,
    pub kind: u64,
}
const NEXA_RC_ENV: u64 = 1;
const NEXA_RC_CELL: u64 = 2;
#[repr(C)]
pub struct NxEnv {
    pub slot_count: i64,
    pub cell_mask: i64,
    // slots follow
}

static NEXA_LIVE_ENV_COUNT: AtomicI64 = AtomicI64::new(0);
static NEXA_LIVE_CELL_COUNT: AtomicI64 = AtomicI64::new(0);
static NEXA_TEST_ALLOC_FAIL_COUNTDOWN: AtomicI64 = AtomicI64::new(-1);

fn nexa_out_of_memory(allocation: &str) -> ! {
    eprintln!("nexa: out of memory allocating {}", allocation);
    std::process::exit(70);
}

fn nexa_test_should_fail_alloc() -> bool {
    loop {
        let cur = NEXA_TEST_ALLOC_FAIL_COUNTDOWN.load(Ordering::SeqCst);
        if cur < 0 { return false; }
        if cur == 0 {
            if NEXA_TEST_ALLOC_FAIL_COUNTDOWN.compare_exchange(0, -1, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                return true;
            }
            continue;
        }
        if NEXA_TEST_ALLOC_FAIL_COUNTDOWN.compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            return false;
        }
    }
}

unsafe fn env_slots(env: *mut NxEnv) -> *mut i64 {
    (env as *mut u8).add(mem::size_of::<NxEnv>()) as *mut i64
}

unsafe fn nexa_rc_alloc(size: usize, kind: u64) -> i64 {
    if nexa_test_should_fail_alloc() { return 0; }
    let total = mem::size_of::<NxRcHeader>() + size;
    let base = calloc(1, total) as *mut NxRcHeader;
    if base.is_null() { return 0; }
    (*base).references = 1;
    (*base).kind = kind;
    (base.add(1) as i64)
}
unsafe fn nexa_rc_header(ptr: i64) -> *mut NxRcHeader {
    if ptr == 0 { return ptr::null_mut(); }
    (ptr as *mut NxRcHeader).sub(1)
}

// ---- strings (header i64 length immediately before char data) ----
unsafe fn str_len_bytes(s: *const u8) -> usize {
    *((s as *const i64).offset(-1)) as usize
}
unsafe fn alloc_nexa_string(bytes: &[u8]) -> i64 {
    let total = mem::size_of::<i64>() + bytes.len() + 1;
    let base = calloc(1, total);
    if base.is_null() { return 0; }
    *(base as *mut i64) = bytes.len() as i64;
    let data = base.add(mem::size_of::<i64>());
    if !bytes.is_empty() { ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()); }
    *data.add(bytes.len()) = 0;
    tag_ptr(data)
}
unsafe fn cstr_from_tagged(tagged: i64) -> *const c_char {
    untag(tagged) as *const c_char
}

// ---- memory/object helpers ----
#[no_mangle]
pub unsafe extern "C" fn nexa_class_new(size: i64) -> i64 {
    if size <= 0 { return 0; }
    calloc(1, size as usize) as i64
}

#[no_mangle]
pub unsafe extern "C" fn nexa_free(ptr: i64) {
    if ptr != 0 {
        free(ptr as *mut u8);
    }
}

#[no_mangle]
pub unsafe extern "C" fn nexa_rc_inc(ptr: i64) {
    let header = nexa_rc_header(ptr);
    if header.is_null() { return; }
    (*header).references = (*header).references.saturating_add(1);
}

#[no_mangle]
pub unsafe extern "C" fn nexa_rc_dec(ptr: i64) {
    let header = nexa_rc_header(ptr);
    if header.is_null() { return; }
    if (*header).references == 0 { return; }
    (*header).references -= 1;
    if (*header).references != 0 { return; }
    if (*header).kind == NEXA_RC_ENV {
        let env = ptr as *mut NxEnv;
        NEXA_LIVE_ENV_COUNT.fetch_sub(1, Ordering::SeqCst);
        let slot_count = (*env).slot_count;
        let cell_mask = (*env).cell_mask;
        let slots = env_slots(env);
        let mut i = 0i64;
        while i < slot_count {
            if (cell_mask & (1i64 << i)) != 0 {
                nexa_rc_dec(*slots.offset(i as isize));
            }
            i += 1;
        }
    } else if (*header).kind == NEXA_RC_CELL {
        NEXA_LIVE_CELL_COUNT.fetch_sub(1, Ordering::SeqCst);
    }
    let kind = (*header).kind;
    let payload_size = if kind == NEXA_RC_ENV {
        mem::size_of::<NxEnv>() + (((*(ptr as *mut NxEnv)).slot_count.max(0)) as usize) * mem::size_of::<i64>()
    } else if kind == NEXA_RC_CELL {
        mem::size_of::<i64>()
    } else {
        0
    };
    let _total = mem::size_of::<NxRcHeader>() + payload_size;
    free(header as *mut u8);
}

#[no_mangle]
pub unsafe extern "C" fn nexa_live_closure_envs() -> i64 { NEXA_LIVE_ENV_COUNT.load(Ordering::SeqCst) }
#[no_mangle]
pub unsafe extern "C" fn nexa_live_capture_cells() -> i64 { NEXA_LIVE_CELL_COUNT.load(Ordering::SeqCst) }
#[no_mangle]
pub unsafe extern "C" fn nexa_test_fail_alloc_after(successful_allocations: i64) {
    NEXA_TEST_ALLOC_FAIL_COUNTDOWN.store(successful_allocations, Ordering::SeqCst);
}

// ---- printing ----
#[no_mangle]
pub unsafe extern "C" fn nexa_print_bool(x: i64) -> i64 {
    println!("{}", if x != 0 { "true" } else { "false" });
    x
}
#[no_mangle]
pub unsafe extern "C" fn nexa_print_i64(x: i64) -> i64 {
    println!("{}", x);
    x
}
#[no_mangle]
pub unsafe extern "C" fn nexa_print_cstr(tagged: i64) -> i64 {
    let s = untag(tagged);
    let len = str_len_bytes(s);
    let bytes = slice::from_raw_parts(s, len);
    let _ = io::stdout().write_all(bytes);
    let _ = io::stdout().write_all(b"\n");
    0
}

#[no_mangle]
pub unsafe extern "C" fn nexa_print_str(p: i64, n: i64) -> i64 {
    let bytes = slice::from_raw_parts(p as *const u8, n.max(0) as usize);
    let _ = io::stdout().write_all(bytes);
    let _ = io::stdout().write_all(b"\n");
    0
}
#[no_mangle]
pub unsafe extern "C" fn nexa_print_f64(x: f64) -> i64 { println!("{}", x); 0 }
#[no_mangle]
pub unsafe extern "C" fn nexa_print_f32(x: f32) -> i64 { println!("{}", x); 0 }

// ---- arrays ----
#[no_mangle]
pub unsafe extern "C" fn nexa_array_new(length: i64) -> i64 {
    let len = if length < 0 { 0 } else { length as usize };
    let total = (len + 1) * mem::size_of::<i64>();
    let buf = calloc(len + 1, mem::size_of::<i64>()) as *mut i64;
    if buf.is_null() { return 0; }
    *buf = len as i64;
    let _ = total;
    (buf.add(1)) as i64
}
#[no_mangle]
pub unsafe extern "C" fn nexa_array_get(array: i64, index: i64) -> i64 { *((array as *const i64).offset(index as isize)) }
#[no_mangle]
pub unsafe extern "C" fn nexa_array_set(array: i64, index: i64, value: i64) -> i64 {
    *((array as *mut i64).offset(index as isize)) = value;
    value
}
#[no_mangle]
pub unsafe extern "C" fn nexa_array_get_f32(array: i64, index: i64) -> i64 {
    let v = *((array as *const i32).offset(index as isize));
    v as i64
}
#[no_mangle]
pub unsafe extern "C" fn nexa_array_set_f32(array: i64, index: i64, value: i64) -> i64 {
    *((array as *mut i32).offset(index as isize)) = value as i32;
    value
}

// ---- strings ops ----
#[no_mangle]
pub unsafe extern "C" fn nexa_concat_str(a: i64, b: i64) -> i64 {
    let left = untag(a);
    let right = untag(b);
    let ll = str_len_bytes(left);
    let rl = str_len_bytes(right);
    let mut out = Vec::with_capacity(ll + rl);
    out.extend_from_slice(slice::from_raw_parts(left, ll));
    out.extend_from_slice(slice::from_raw_parts(right, rl));
    alloc_nexa_string(&out)
}
#[no_mangle]
pub unsafe extern "C" fn nexa_from_cstring(src_ptr: i64, n: i64) -> i64 {
    let p = untag(src_ptr);
    let len = if n < 0 { 0 } else { n as usize };
    let bytes = slice::from_raw_parts(p as *const u8, len);
    // return untagged pointer (codegen ORs tag)
    let s = alloc_nexa_string(bytes);
    s & i64::MAX
}
#[no_mangle]
pub unsafe extern "C" fn nexa_str_eq(a: i64, b: i64) -> i64 {
    let la = untag(a); let lb = untag(b);
    let al = str_len_bytes(la); let bl = str_len_bytes(lb);
    if al != bl { return 0; }
    let as_ = slice::from_raw_parts(la, al);
    let bs = slice::from_raw_parts(lb, bl);
    if as_ == bs { 1 } else { 0 }
}
#[no_mangle]
pub unsafe extern "C" fn nexa_strlen(tagged: i64) -> i64 {
    let s = untag(tagged);
    str_len_bytes(s) as i64
}
#[no_mangle]
pub unsafe extern "C" fn nexa_char_at(tagged: i64, index: i64) -> i64 {
    let s = untag(tagged);
    let byte = *s.add(index as usize);
    alloc_nexa_string(&[byte])
}
#[no_mangle]
pub unsafe extern "C" fn nexa_str_free(tagged: i64) {
    let buf = untag(tagged);
    let base = buf.sub(mem::size_of::<i64>());
    free(base);
}

// ---- env/cell/closure ----
#[no_mangle]
pub unsafe extern "C" fn nexa_env_new(slot_count: i64, cell_mask: i64) -> i64 {
    let slots = if slot_count < 0 { 0 } else { slot_count as usize };
    let size = mem::size_of::<NxEnv>() + slots * mem::size_of::<i64>();
    let ptr = nexa_rc_alloc(size, NEXA_RC_ENV);
    if ptr == 0 { nexa_out_of_memory("closure environment"); }
    let env = ptr as *mut NxEnv;
    (*env).slot_count = slot_count;
    (*env).cell_mask = cell_mask;
    // slots zeroed by calloc in nexa_rc_alloc
    NEXA_LIVE_ENV_COUNT.fetch_add(1, Ordering::SeqCst);
    ptr
}
#[no_mangle]
pub unsafe extern "C" fn nexa_env_get(env: i64, slot: i64) -> i64 {
    let env = env as *mut NxEnv;
    *env_slots(env).offset(slot as isize)
}
#[no_mangle]
pub unsafe extern "C" fn nexa_env_set(env: i64, slot: i64, value: i64) -> i64 {
    let env = env as *mut NxEnv;
    *env_slots(env).offset(slot as isize) = value;
    value
}
#[no_mangle]
pub unsafe extern "C" fn nexa_cell_new(value: i64) -> i64 {
    let ptr = nexa_rc_alloc(mem::size_of::<i64>(), NEXA_RC_CELL);
    if ptr == 0 { nexa_out_of_memory("mutable capture cell"); }
    *(ptr as *mut i64) = value;
    NEXA_LIVE_CELL_COUNT.fetch_add(1, Ordering::SeqCst);
    ptr
}
#[no_mangle]
pub unsafe extern "C" fn nexa_cell_get(cell: i64) -> i64 { *(cell as *const i64) }
#[no_mangle]
pub unsafe extern "C" fn nexa_cell_set(cell: i64, value: i64) -> i64 { *(cell as *mut i64) = value; value }
#[no_mangle]
pub unsafe extern "C" fn nexa_closure_new(code_ptr: i64, env_ptr: i64) -> i64 {
    let closure = malloc(mem::size_of::<NxClosure>()) as *mut NxClosure;
    if closure.is_null() {
        nexa_rc_dec(env_ptr);
        nexa_out_of_memory("closure object");
    }
    (*closure).code_ptr = code_ptr;
    (*closure).env_ptr = env_ptr;
    closure as i64
}
#[no_mangle]
pub unsafe extern "C" fn nexa_closure_call(closure_ptr: i64) -> i64 {
    let c = closure_ptr as *mut NxClosure;
    let code: extern "C" fn(i64) -> i64 = mem::transmute((*c).code_ptr as usize);
    code((*c).env_ptr)
}

// ---- io/parse ----
#[no_mangle]
pub unsafe extern "C" fn nexa_stdin_line() -> i64 {
    let mut input = String::new();
    let _ = io::stdin().read_line(&mut input);
    if input.ends_with('\n') { input.pop(); if input.ends_with('\r') { input.pop(); } }
    alloc_nexa_string(input.as_bytes())
}
#[no_mangle]
pub unsafe extern "C" fn nexa_std_parse_number(tagged: i64) -> i64 {
    let s = CStr::from_ptr(cstr_from_tagged(tagged)).to_string_lossy();
    match s.trim().parse::<f64>() {
        Ok(d) => d as i64,
        Err(_) => { eprintln!("nexa runtime error: std.parseNumber failed to parse \"{}\" as a number", s); std::process::exit(1); }
    }
}

// ---- time/fs ----
#[no_mangle]
pub unsafe extern "C" fn nexa_time_now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(_) => -1,
    }
}
#[no_mangle]
pub unsafe extern "C" fn nexa_fs_read_file(path_ptr: i64) -> i64 {
    let path = CStr::from_ptr(cstr_from_tagged(path_ptr)).to_string_lossy();
    match fs::read(&*path) {
        Ok(bytes) => {
            let p = malloc(bytes.len() + 1);
            if p.is_null() { return 0; }
            if !bytes.is_empty() { ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()); }
            *p.add(bytes.len()) = 0;
            p as i64
        }
        Err(_) => 0,
    }
}
#[no_mangle]
pub unsafe extern "C" fn nexa_fs_read_file_len(path_ptr: i64) -> i64 {
    let path = CStr::from_ptr(cstr_from_tagged(path_ptr)).to_string_lossy();
    match fs::metadata(&*path) { Ok(m) => m.len() as i64, Err(_) => -1 }
}
#[no_mangle]
pub unsafe extern "C" fn nexa_fs_write_file(path_ptr: i64, data_ptr: i64, len: i64, append: i64) -> i64 {
    let path = CStr::from_ptr(cstr_from_tagged(path_ptr)).to_string_lossy();
    let data = slice::from_raw_parts(untag(data_ptr), len.max(0) as usize);
    let res = if append != 0 {
        OpenOptions::new().create(true).append(true).open(&*path).and_then(|mut f| f.write_all(data).map(|_| data.len()))
    } else {
        fs::write(&*path, data).map(|_| data.len())
    };
    match res { Ok(n) => n as i64, Err(_) => -1 }
}
#[no_mangle]
pub unsafe extern "C" fn nexa_fs_exists(path_ptr: i64) -> i64 {
    let path = CStr::from_ptr(cstr_from_tagged(path_ptr)).to_string_lossy();
    if std::path::Path::new(&*path).exists() { 1 } else { 0 }
}

// ---- process stubs (POSIX-specific behavior not available on Windows as-is) ----
#[no_mangle] pub unsafe extern "C" fn nexa_process_fork() -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_process_exec1(_path: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_process_exec2(_path: i64, _arg1: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_process_pipe() -> i64 { 0 }
#[no_mangle] pub unsafe extern "C" fn nexa_process_pipe_read(_p: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_process_pipe_write(_p: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_process_wait(_pid: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_process_exit(code: i64) { io::stdout().flush().ok(); std::process::exit(code as i32); }

// ---- net stubs (POSIX sockets) ----
#[no_mangle] pub unsafe extern "C" fn nexa_net_sockaddr_in(_port: i64, _addr: i64) -> i64 { 0 }
#[no_mangle] pub unsafe extern "C" fn nexa_net_socket(_domain: i64, _type: i64, _protocol: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_net_setsockopt(_fd: i64, _level: i64, _option: i64, _value: i64, _length: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_net_bind(_fd: i64, _addr: i64, _len: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_net_listen(_fd: i64, _backlog: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_net_accept(_fd: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_net_recv(_fd: i64, _buf: i64, _n: i64, _flags: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_net_send(_fd: i64, _buf: i64, _n: i64, _flags: i64) -> i64 { -1 }
#[no_mangle] pub unsafe extern "C" fn nexa_net_close(_fd: i64) -> i64 { -1 }
