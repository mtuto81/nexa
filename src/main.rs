use swc_common::{sync::Lrc, FileName, SourceMap, Spanned};
use swc_ecma_ast::{EsVersion, Module as SwcModule};
use swc_ecma_parser::{lexer::Lexer, Parser as SwcParser, StringInput, Syntax, TsSyntax};
use std::{collections::{HashMap, HashSet}, env, fs, path::{Path, PathBuf}, process::Command};
mod ir;
mod modules;
mod lowering;
// The old lowering parser is retained only for its historical unit tests.
// Production compilation consumes the checked SWC AST directly.
#[cfg(test)]
mod parser;
mod stdlib;
mod codegen;

#[cfg(test)]
use parser::{Parser, Tok};

mod checker;
use checker::check_module_with_externs;
use codegen::Compiler;
use ir::Ty;
fn leak_str(s: &str) -> &'static str { Box::leak(s.to_string().into_boxed_str()) }

// Keep the native runtime in the compiler binary, just like the bundled
// std/*.ts modules. The runtime is Rust source; it is compiled to a staticlib
// on first use and cached in the system temp directory. GCC still performs the
// final link so user programs keep the normal C/ELF toolchain behaviour.
const EMBEDDED_RUNTIME_RS: &str = include_str!("../runtime.rs");

/// Compile the embedded Rust runtime to a cached static library and return its
/// path. The cache key is a hash of the runtime source, so editing runtime.rs
/// automatically produces a fresh library while unchanged builds reuse one.
fn runtime_staticlib() -> Result<PathBuf, String> {
    static CACHED: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    CACHED.get_or_init(build_runtime_staticlib).clone()
}

fn build_runtime_staticlib() -> Result<PathBuf, String> {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    EMBEDDED_RUNTIME_RS.hash(&mut hasher);
    let destination = env::temp_dir().join(format!("nexa-runtime-{:016x}.a", hasher.finish()));
    if destination.is_file() {
        return Ok(destination);
    }

    let build_temp = BuildTempDir::new()?;
    let source = build_temp.path.join("runtime.rs");
    fs::write(&source, EMBEDDED_RUNTIME_RS)
        .map_err(|e| format!("cannot materialize embedded Rust runtime: {e}"))?;
    let output = build_temp.path.join("libruntime.a");
    let status = Command::new("rustc")
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "staticlib",
            "-C",
            "opt-level=2",
            "-C",
            "panic=abort",
            "-A",
            "warnings",
            "-o",
        ])
        .arg(&output)
        .arg(&source)
        .status()
        .map_err(|e| format!("cannot run rustc to build the embedded runtime: {e}"))?;
    if !status.success() {
        return Err("failed to compile the embedded Rust runtime".into());
    }
    match fs::rename(&output, &destination) {
        Ok(()) => Ok(destination),
        // Another compiler process may have won the race; their library is
        // byte-for-byte equivalent because it came from the same source hash.
        Err(_) if destination.is_file() => Ok(destination),
        Err(error) => Err(format!("cannot cache compiled runtime: {error}")),
    }
}

/// A per-invocation scratch directory for the object and materialized runtime.
/// Creating the directory atomically prevents concurrent compiler processes
/// from sharing or overwriting each other's linker inputs.
struct BuildTempDir {
    path: PathBuf,
}

impl BuildTempDir {
    fn new() -> Result<Self, String> {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let temp_root = env::temp_dir();
        for _ in 0..100 {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = temp_root.join(format!("nexa-build-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("cannot create build temp directory: {error}")),
            }
        }
        Err("cannot allocate a unique build temp directory after 100 attempts".into())
    }
}

impl Drop for BuildTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_swc_module(source: &str, filename: &str) -> Result<SwcModule, String> {
    parse_swc_module_with_base(source, filename).map(|(module, _)| module)
}

fn parse_swc_module_with_base(source: &str, filename: &str) -> Result<(SwcModule, u32), String> {
    let cm: Lrc<SourceMap> = Default::default();
    let fm = cm.new_source_file(FileName::Custom(filename.into()).into(), source.to_string());
    let base = fm.start_pos.0;
    checker::set_diagnostic_source(filename, source, base);
    let lexer = Lexer::new(
        Syntax::Typescript(TsSyntax { tsx: false, decorators: true, ..Default::default() }),
        EsVersion::latest(),
        StringInput::from(&*fm),
        None,
    );
    let mut parser = SwcParser::new_from(lexer);
    let module = parser.parse_module().map_err(|e| checker::diagnostic_at(e.span(), format!("TypeScript syntax error: {e:?}")))?;
    let errors = parser.take_errors();
    if let Some(error) = errors.into_iter().next() { return Err(checker::diagnostic_at(error.span(), format!("TypeScript syntax error: {error:?}"))); }
    Ok((module, base))
}

fn parse_typescript(source: &str, filename: &str) -> Result<(), String> {
    let (externs, clean) = extract_extern_blocks_named(source, filename)?;
    let swc_src = blank_defer_markers(&blank_unsafe_markers_named(&clean, filename)?)?;
    let module = parse_swc_module(&swc_src, filename)?;
    check_module_with_externs(&module, &externs, &HashMap::new()).map(|_| ())
}

#[derive(Clone, Debug)]
struct ExternSig { params: Vec<Ty>, ret: Ty }

fn is_ident_byte(c: u8) -> bool { c.is_ascii_alphanumeric() || c == b'_' }

fn skip_string(b: &[u8], mut i: usize) -> usize {
    let q = b[i];
    i += 1;
    while i < b.len() && b[i] != q { if b[i] == b'\\' { i += 1; } i += 1; }
    (i + 1).min(b.len())
}

fn find_word_from(s: &str, keyword: &str, from: usize) -> Option<usize> {
    let b = s.as_bytes();
    let kw = keyword.as_bytes();
    let mut i = from;
    while i < b.len() {
        if b[i] == b'"' || b[i] == b'\'' { i = skip_string(b, i); continue; }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' { while i < b.len() && b[i] != b'\n' { i += 1; } continue; }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' { i += 2; while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') { i += 1; } i += 2; continue; }
        if b[i] == kw[0] && (i == 0 || !is_ident_byte(b[i - 1])) && i + kw.len() <= b.len() && &b[i..i + kw.len()] == kw && (i + kw.len() == b.len() || !is_ident_byte(b[i + kw.len()])) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn match_brace(s: &str, open: usize) -> Result<usize, String> {
    let b = s.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < b.len() {
        if b[i] == b'"' || b[i] == b'\'' { i = skip_string(b, i); continue; }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' { while i < b.len() && b[i] != b'\n' { i += 1; } continue; }
        if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' { i += 2; while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') { i += 1; } i += 2; continue; }
        if b[i] == b'{' { depth += 1; }
        if b[i] == b'}' { depth -= 1; if depth == 0 { return Ok(i); } }
        i += 1;
    }
    Err("unbalanced braces".into())
}

fn extern_scalar_ty(name: &str, ret: bool) -> Result<Ty, String> {
    match name {
        "number" => Ok(Ty::Number),
        "i64" => Ok(Ty::I64),
        "u64" => Ok(Ty::U64),
        "boolean" => Ok(Ty::Boolean),
        "f32" => Ok(Ty::F32),
        "f64" => Ok(Ty::F64),
        "Pointer" => Ok(Ty::Pointer),
        "void" if ret => Ok(Ty::Void),
        // Any other bare identifier is a fixed-layout class/struct type. A class
        // used in an extern "C" signature is passed/returned BY VALUE under the
        // System V AMD64 ABI: its fields (each stored in an 8-byte slot on the
        // current class layout) become INTEGER eightbytes, register-passed for
        // small structs and stack-passed for larger ones.
        name if name != "void" => Ok(Ty::Class(leak_str(name))),
        _ => Err("void is only valid as an extern return type".into()),
    }
}

fn parse_extern_block(inner: &str) -> Result<Vec<(String, ExternSig)>, String> {
    use swc_ecma_ast::{Decl, ModuleItem, Stmt, Pat, TsType, TsKeywordTypeKind};
    fn scalar(ann: &swc_ecma_ast::TsTypeAnn, ret: bool) -> Result<Ty, String> {
        let name = match &*ann.type_ann {
            TsType::TsKeywordType(k) => match k.kind {
                TsKeywordTypeKind::TsNumberKeyword => "number",
                TsKeywordTypeKind::TsBooleanKeyword => "boolean",
                TsKeywordTypeKind::TsStringKeyword => "string",
                TsKeywordTypeKind::TsVoidKeyword => "void",
                _ => return Err("unsupported extern type".into()),
            },
            TsType::TsTypeRef(r) if r.type_params.is_none() => match &r.type_name {
                swc_ecma_ast::TsEntityName::Ident(i) => return extern_scalar_ty(i.sym.as_ref(), ret),
                _ => return Err("extern types must be simple names".into()),
            },
            _ => return Err("extern types must be simple names".into()),
        };
        extern_scalar_ty(name, ret)
    }
    let cm: Lrc<SourceMap> = Default::default();
    let file = cm.new_source_file(FileName::Custom("<extern>".into()).into(), inner.to_string());
    let lexer = Lexer::new(Syntax::Typescript(TsSyntax::default()), EsVersion::latest(), StringInput::from(&*file), None);
    let mut parser = SwcParser::new_from(lexer);
    let module = parser.parse_module().map_err(|e| format!("invalid extern declaration: {e:?}"))?;
    if let Some(e) = parser.take_errors().into_iter().next() { return Err(format!("invalid extern declaration: {e:?}")); }
    let mut out = Vec::new();
    for item in module.body {
        let ModuleItem::Stmt(Stmt::Decl(Decl::Fn(f))) = item else {
            return Err("extern \"C\" blocks may contain only function signatures".into());
        };
        if f.function.body.is_some() || f.function.type_params.is_some() {
            return Err("extern functions must be non-generic signatures without bodies".into());
        }
        let name = f.ident.sym.to_string();
        let mut params = Vec::new();
        for p in &f.function.params {
            let Pat::Ident(i) = &p.pat else { return Err(format!("extern parameter in {name} must be an identifier")); };
            let ann = i.type_ann.as_deref().ok_or_else(|| format!("extern parameters require type annotations in {name}"))?;
            params.push(scalar(ann, false)?);
        }
        let ann = f.function.return_type.as_deref().ok_or_else(|| format!("extern function {name} requires a return type annotation"))?;
        out.push((name, ExternSig { params, ret: scalar(ann, true)? }));
    }
    Ok(out)
}

fn extract_extern_blocks(source: &str) -> Result<(HashMap<String, ExternSig>, String), String> {
    extract_extern_blocks_named(source, "<input>")
}

pub(crate) fn extract_extern_blocks_named(source: &str, filename: &str) -> Result<(HashMap<String, ExternSig>, String), String> {
    let mut out: Vec<u8> = source.as_bytes().to_vec();
    let mut externs: HashMap<String, ExternSig> = HashMap::new();
    let mut search_from = 0usize;
    while let Some(start) = find_word_from(source, "extern", search_from) {
        let b = source.as_bytes();
        let mut i = start + "extern".len();
        while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
        if i >= b.len() || b[i] != b'"' { return Err(checker::diagnostic_at_offset(filename, source, start, "expected an ABI string literal after extern".into())); }
        i += 1;
        let q = i;
        while i < b.len() && b[i] != b'"' { i += 1; }
        if i >= b.len() { return Err(checker::diagnostic_at_offset(filename, source, start, "unterminated ABI string after extern".into())); }
        let abi = &source[q..i];
        i += 1;
        if abi != "C" { return Err(checker::diagnostic_at_offset(filename, source, start, format!("unsupported extern ABI \"{abi}\"; only \"C\" is supported"))); }
        while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
        if i >= b.len() || b[i] != b'{' { return Err(checker::diagnostic_at_offset(filename, source, start, "expected { to open the extern \"C\" block".into())); }
        let close = match_brace(source, i).map_err(|_| checker::diagnostic_at_offset(filename, source, start, "unterminated extern \"C\" block".to_string()))?;
        for (name, sig) in parse_extern_block(&source[i + 1..close]).map_err(|error| checker::diagnostic_at_offset(filename, source, start, error))? {
            if externs.insert(name.clone(), sig).is_some() { return Err(checker::diagnostic_at_offset(filename, source, start, format!("duplicate extern declaration of {name}"))); }
        }
        for slot in out.iter_mut().take(close + 1).skip(start) { *slot = b' '; }
        search_from = close + 1;
    }
    Ok((externs, String::from_utf8(out).map_err(|e| e.to_string())?))
}

fn blank_unsafe_markers(source: &str) -> Result<String, String> {
    blank_unsafe_markers_named(source, "<input>")
}

pub(crate) fn blank_unsafe_markers_named(source: &str, filename: &str) -> Result<String, String> {
    let mut out: Vec<u8> = source.as_bytes().to_vec();
    let mut search_from = 0usize;
    while let Some(start) = find_word_from(source, "unsafe", search_from) {
        let b = source.as_bytes();
        let mut i = start + "unsafe".len();
        while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
        if i >= b.len() || b[i] != b'{' { return Err(checker::diagnostic_at_offset(filename, source, start, "`unsafe` must be followed by a { ... } block".into())); }
        let close = match_brace(source, i).map_err(|_| checker::diagnostic_at_offset(filename, source, start, "unterminated unsafe block".to_string()))?;
        for slot in out.iter_mut().take(start + "unsafe".len()).skip(start) { *slot = b' '; }
        out[i] = b' ';
        out[close] = b' ';
        search_from = i + 1;
    }
    Ok(String::from_utf8(out).map_err(|e| e.to_string())?)
}

// `defer` is a Nexa-only statement. The SWC checker sees its body through a
// harmless TypeScript block so type checking still covers deferred code; the
// Nexa parser/code generator preserve the actual function-exit semantics.
pub(crate) fn blank_defer_markers(source: &str) -> Result<String, String> {
    let mut out = source.as_bytes().to_vec();
    let mut search_from = 0usize;
    while let Some(start) = find_word_from(source, "defer", search_from) {
        let mut brace = start + "defer".len();
        while brace < source.len() && source.as_bytes()[brace].is_ascii_whitespace() { brace += 1; }
        if brace < source.len() && source.as_bytes()[brace] == b'{' {
            out[start..start + "defer".len()].fill(b' ');
            search_from = brace + 1;
        } else {
            search_from = start + "defer".len();
        }
    }
    String::from_utf8(out).map_err(|error| error.to_string())
}

#[derive(Clone, Debug)]
pub(crate) enum Expr {
    Num(i64), UNum(u64), FNum(f64), Bool(bool), Str(Vec<u8>), Array(Vec<Expr>),
    Index(Box<Expr>, Box<Expr>),
    Var(String),
    FieldAccess(Box<Expr>, String),
    MethodCall(Box<Expr>, String, Vec<Expr>),
    New(String, Vec<Expr>),
    Unary(char, Box<Expr>),
    Bin(Box<Expr>, String, Box<Expr>),
    Call(String, Vec<Expr>),
    CallGeneric(String, ir::IrType, Vec<Expr>),
    CallClosure(Box<Expr>),
    Closure(Vec<Stmt>),
    // Object literal. `String` is the synthesized per-site layout name (a
    // struct registered in the compiler under a unique `__objlit_n`), followed
    // by the literal's fields in declaration order with their value exprs.
    // Every literal site gets its own layout.
    ObjectLiteral(String, Vec<(String, Expr)>),
}
#[derive(Clone, Debug)]
pub(crate) enum Stmt {
    Let(String, Option<ir::IrType>, Expr),
    Assign(String, Expr),
    FieldAssign(Box<Expr>, String, Expr),
    IndexAssign(Expr, Expr, Expr),
    Return(Expr),
    Expr(Expr),
    If(Expr, Vec<Stmt>, Vec<Stmt>),
    While(Expr, Vec<Stmt>),
    For(Box<Stmt>, Expr, Box<Stmt>, Vec<Stmt>),
    ForOf(Expr, String, Vec<Stmt>),
    Block(Vec<Stmt>),
    Defer(Vec<Stmt>),
}
#[derive(Clone, Debug)]
pub(crate) struct Fun {
    pub(crate) name: String,
    pub(crate) params: Vec<String>,
    pub(crate) param_types: Vec<ir::IrType>,
    pub(crate) return_type: ir::IrType,
    pub(crate) body: Vec<Stmt>,
    pub(crate) type_param: Option<String>,
}
#[derive(Clone, Debug)]
pub(crate) struct ClassDecl {
    pub(crate) name: String,
    pub(crate) fields: Vec<(String, ir::IrType)>,
    pub(crate) constructor: Fun,
    pub(crate) methods: Vec<Fun>,
}
#[derive(Clone, Debug)]
pub(crate) struct InterfaceDecl {
    pub(crate) name: String,
    pub(crate) fields: Vec<(String, ir::IrType)>,
}
#[derive(Clone, Debug)]
pub(crate) struct GlobalDecl {
    pub(crate) name: String,
    pub(crate) ty: ir::IrType,
    pub(crate) init: Expr,
}

pub(crate) const GLOBAL_INIT_FN: &str = "__nexa_globals_init";

fn inject_global_init(functions: &mut Vec<Fun>, globals: &[GlobalDecl]) {
    if globals.is_empty() { return; }
    let call = Stmt::Expr(Expr::Call(GLOBAL_INIT_FN.to_string(), vec![]));
    for f in functions.iter_mut() {
        if f.name == "main" {
            f.body.insert(0, call);
            break;
        }
    }
}

fn ty_tag(ty: ir::IrType) -> String { match ty { ir::IrType::Number => "number".into(), ir::IrType::I64 => "i64".into(), ir::IrType::U64 => "u64".into(), ir::IrType::Boolean => "boolean".into(), ir::IrType::String => "string".into(), ir::IrType::Pointer => "Pointer".into(), ir::IrType::NumberArray => "numberArray".into(), ir::IrType::StringArray => "stringArray".into(), ir::IrType::Float32Array => "f32Array".into(), ir::IrType::Float64Array => "f64Array".into(), ir::IrType::F32 => "f32".into(), ir::IrType::F64 => "f64".into(), ir::IrType::ClosureNumber => "closureNumber".into(), ir::IrType::Void => "void".into(), ir::IrType::Any => "any".into(), ir::IrType::TParam => "TParam".into(), ir::IrType::Class(name) => format!("class.{name}") } }

fn main() { if let Err(e) = run() { eprintln!("nexa: {e}"); std::process::exit(1); } }
#[cfg(test)]
fn strip_top_level_entry_call(source: &str) -> String {
    let mut out = source.as_bytes().to_vec();
    let mut start = 0;
    for line in source.split_inclusive('\n') {
        let end = start + line.len();
        if line.trim() == "main();" {
            for byte in out.iter_mut().take(end).skip(start) {
                if *byte != b'\n' && *byte != b'\r' { *byte = b' '; }
            }
        }
        start = end;
    }
    String::from_utf8(out).unwrap_or_else(|_| source.to_string())
}

#[cfg(test)]
fn parse_nexa(source: &str) -> Result<(Vec<ClassDecl>, Vec<InterfaceDecl>, Vec<Fun>, Vec<GlobalDecl>), String> {
    let (externs, clean) = extract_extern_blocks(source)?;
    parse_nexa_with_externs(&clean, &externs)
}

#[cfg(test)]
fn parse_nexa_with_externs(source: &str, externs: &HashMap<String, ExternSig>) -> Result<(Vec<ClassDecl>, Vec<InterfaceDecl>, Vec<Fun>, Vec<GlobalDecl>), String> {
    parse_nexa_with_externs_and_ns(source, externs, &HashMap::new())
}

#[cfg(test)]
fn parse_nexa_with_externs_and_ns(source: &str, externs: &HashMap<String, ExternSig>, namespaces: &HashMap<String, HashSet<String>>) -> Result<(Vec<ClassDecl>, Vec<InterfaceDecl>, Vec<Fun>, Vec<GlobalDecl>), String> {
    let lowered_src = strip_top_level_entry_call(source);
    let (tokens, positions) = parser::lex_with_positions(&lowered_src).map_err(|(offset, error)| checker::diagnostic_at_current_offset(offset, error))?;
    let mut p = Parser { t: tokens, positions, p: 0, unsafe_depth: 0, extern_names: externs.keys().cloned().collect(), scope_type_param: None, obj_lit_index: 0, namespaces: namespaces.clone() };
    let result = (|| {
    let mut classes = Vec::new();
    let mut interfaces = Vec::new();
    let mut functions = Vec::new();
    let mut globals = Vec::new();
    while !matches!(p.peek(), Tok::Eof) {
        if matches!(p.peek(), Tok::Id(k) if k == "interface") {
            // Type-only structural shape; produces no runtime code. The fields
            // become a compile-time "layout" (8-byte slot per field, in
            // declaration order) so field access through an interface-typed
            // value lowers against the same offsets a satisfying class uses.
            p.eat();
            let name = p.id()?;
            if classes.iter().any(|c: &ClassDecl| c.name == name) {
                return Err(format!("duplicate top-level declaration `{name}` (an interface and a class may not share a name)"));
            }
            p.expect(|x| matches!(x, Tok::LBrace), "expected {")?;
            let mut fields = Vec::new();
            while !matches!(p.peek(), Tok::RBrace | Tok::Eof) {
                let field_name = p.id()?;
                if !matches!(p.peek(), Tok::Colon) { return Err(format!("interface field `{field_name}` requires a type annotation")); }
                let ty = p.annotation(None)?.ok_or_else(|| format!("interface field `{field_name}` requires a type annotation"))?;
                if !matches!(ty, ir::IrType::Number | ir::IrType::Boolean | ir::IrType::String | ir::IrType::Pointer) {
                    return Err(format!("interface field `{field_name}` must be number, boolean, string, or Pointer; got {ty:?}"));
                }
                fields.push((field_name, ty));
                p.expect(|x| matches!(x, Tok::Semi), "expected ;")?;
            }
            p.expect(|x| matches!(x, Tok::RBrace), "expected }")?;
            interfaces.push(InterfaceDecl { name, fields });
        } else if matches!(p.peek(), Tok::Id(k) if k == "class") {
            p.eat();
            let name = p.id()?;
            // `class Coord implements Point` — a compile-time contract verified
            // by the checker; the parser skips the clause (each named interface
            // must already be declared before the class).
            if matches!(p.peek(), Tok::Id(k) if k == "implements") {
                p.eat();
                loop {
                    let _iface = p.id()?;
                    if matches!(p.peek(), Tok::Comma) { p.eat(); } else { break; }
                }
            }
            p.expect(|x| matches!(x, Tok::LBrace), "expected {")?;
            let mut fields = Vec::new();
            let mut constructor_body = None;
            let mut constructor_param_names = Vec::new();
            let mut constructor_param_tys = Vec::new();
            let mut methods = Vec::new();
            while !matches!(p.peek(), Tok::RBrace | Tok::Eof) {
                if matches!(p.peek(), Tok::Id(k) if k == "constructor") {
                    p.eat();
                    p.expect(|x| matches!(x, Tok::LParen), "expected (")?;
                    if !matches!(p.peek(), Tok::RParen) {
                        loop {
                            let param_name = p.id()?;
                            let ty = p.annotation(None)?.unwrap_or(ir::IrType::Any);
                            constructor_param_names.push(param_name);
                            constructor_param_tys.push(ty);
                            if matches!(p.peek(), Tok::Comma) { p.eat(); } else { break; }
                        }
                    }
                    p.expect(|x| matches!(x, Tok::RParen), "expected )")?;
                    constructor_body = Some(p.block()?);
                } else if matches!(p.peek(), Tok::Id(k) if k == "let" || k == "const") {
                    p.eat();
                    let field_name = p.id()?;
                    let annotation = p.annotation(None)?;
                    let ty = annotation.unwrap_or(ir::IrType::Number);
                    fields.push((field_name, ty));
                    p.expect(|x| matches!(x, Tok::Semi), "expected ;")?;
                } else if matches!(p.peek(), Tok::Id(_)) && matches!(p.t.get(p.p + 1), Some(Tok::Colon)) {
                    let field_name = p.id()?;
                    let annotation = p.annotation(None)?;
                    let ty = annotation.unwrap_or(ir::IrType::Number);
                    fields.push((field_name, ty));
                    p.expect(|x| matches!(x, Tok::Semi), "expected ;")?;
                } else {
                    let method_name = p.id()?;
                    p.expect(|x| matches!(x, Tok::LParen), "expected (")?;
                    let mut params = Vec::new();
                    let mut param_types = Vec::new();
                    if !matches!(p.peek(), Tok::RParen) {
                        loop {
                            let param_name = p.id()?;
                            let ty = p.annotation(None)?.unwrap_or(ir::IrType::Any);
                            params.push(param_name);
                            param_types.push(ty);
                            if matches!(p.peek(), Tok::Comma) { p.eat(); } else { break; }
                        }
                    }
                    p.expect(|x| matches!(x, Tok::RParen), "expected )")?;
                    let return_type = p.annotation(None)?.unwrap_or(ir::IrType::Any);
                    let body = p.block()?;
                    let full_name = format!("{name}.{method_name}");
                    let mut all_params = vec!["this".to_string()];
                    all_params.extend(params);
                    let mut all_param_types = vec![ir::IrType::Class(leak_str(&name))];
                    all_param_types.extend(param_types);
                    methods.push(Fun { name: full_name, params: all_params, param_types: all_param_types, return_type, body, type_param: None });
                }
            }
            p.expect(|x| matches!(x, Tok::RBrace), "expected }")?;
            let mut ctor_params = vec!["this".to_string()];
            let mut ctor_param_types = vec![ir::IrType::Class(leak_str(&name))];
            ctor_params.extend(constructor_param_names);
            ctor_param_types.extend(constructor_param_tys);
            let ctor_name = format!("{name}__constructor");
            let constructor = Fun { name: ctor_name, params: ctor_params, param_types: ctor_param_types, return_type: ir::IrType::Void, body: constructor_body.unwrap_or_default(), type_param: None };
            classes.push(ClassDecl { name, fields, constructor, methods });
        } else if matches!(p.peek(), Tok::Id(k) if k == "let" || k == "const") {
            if let Stmt::Let(n, annotation, e) = p.stmt()? {
                let ty = annotation.filter(|t| matches!(t, ir::IrType::Number | ir::IrType::I64 | ir::IrType::U64 | ir::IrType::Boolean | ir::IrType::String | ir::IrType::F32 | ir::IrType::F64)).ok_or_else(|| format!("top-level global `{n}` requires an explicit numeric, boolean, or string type annotation"))?;
                globals.push(GlobalDecl { name: n, ty, init: e });
            } else {
                return Err("internal: expected a let/const declaration at top level".into());
            }
        } else {
            functions.push(p.fun()?);
        }
    }
    Ok((classes, interfaces, functions, globals))
    })();
    result.map_err(|error| checker::diagnostic_at_current_offset(p.current_offset(), error))
}

fn monomorphize(functions: Vec<Fun>) -> Result<Vec<Fun>, String> {
    let mut generics: HashMap<String, Fun> = HashMap::new();
    let mut program: Vec<Fun> = Vec::new();
    for f in functions {
        match f.type_param {
            Some(_) => { if generics.insert(f.name.clone(), f).is_some() { return Err(format!("duplicate definition of generic function {}", generics.keys().last().unwrap_or(&String::new()))); } }
            None => program.push(f),
        }
    }
    if generics.is_empty() { return Ok(program); }
    let mut pending: Vec<(String, ir::IrType)> = Vec::new();
    for f in program.iter_mut() {
        rewrite_generic_calls(&mut f.body, &mut pending, None)?;
    }
    let mut instances: HashMap<String, Fun> = HashMap::new();
    while !pending.is_empty() {
        let (gname, ty) = pending.remove(0);
        let generic = generics.get(&gname).ok_or_else(|| format!("call to unknown generic function {gname}"))?.clone();
        let mangled = format!("{}.{}", gname, ty_tag(ty));
        if instances.contains_key(&mangled) { continue; }
        let mut inst = generic;
        inst.name = mangled.clone();
        inst.type_param = None;
        subst_fun(&mut inst, ty);
        rewrite_generic_calls(&mut inst.body, &mut pending, Some(ty))?;
        instances.insert(mangled, inst);
    }
    for (_, inst) in instances {
        program.push(inst);
    }
    Ok(program)
}

fn rewrite_generic_calls(stmts: &mut [Stmt], pending: &mut Vec<(String, ir::IrType)>, subst: Option<ir::IrType>) -> Result<(), String> {
    for s in stmts {
        match s {
            Stmt::Let(_, _, e) | Stmt::Assign(_, e) | Stmt::Return(e) | Stmt::Expr(e) => rewrite_generic_calls_expr(e, pending, subst)?,
            Stmt::FieldAssign(obj, _, e) => { rewrite_generic_calls_expr(obj, pending, subst)?; rewrite_generic_calls_expr(e, pending, subst)?; }
            Stmt::IndexAssign(a, i, e) => { rewrite_generic_calls_expr(a, pending, subst)?; rewrite_generic_calls_expr(i, pending, subst)?; rewrite_generic_calls_expr(e, pending, subst)?; }
            Stmt::If(c, y, n) => { rewrite_generic_calls_expr(c, pending, subst)?; rewrite_generic_calls(y, pending, subst)?; rewrite_generic_calls(n, pending, subst)?; }
            Stmt::While(c, b) => { rewrite_generic_calls_expr(c, pending, subst)?; rewrite_generic_calls(b, pending, subst)?; }
            Stmt::For(init, c, u, b) => {
                if let Stmt::Let(_, _, e) | Stmt::Expr(e) = &mut **init { rewrite_generic_calls_expr(e, pending, subst)?; }
                rewrite_generic_calls_expr(c, pending, subst)?;
                if let Stmt::Expr(e) = &mut **u { rewrite_generic_calls_expr(e, pending, subst)?; }
                else if let Stmt::Let(_, _, e) = &mut **u { rewrite_generic_calls_expr(e, pending, subst)?; }
                rewrite_generic_calls(b, pending, subst)?;
            }
            Stmt::Block(b) => rewrite_generic_calls(b, pending, subst)?,
            Stmt::Defer(b) => rewrite_generic_calls(b, pending, subst)?,
            Stmt::ForOf(iter, _, b) => { rewrite_generic_calls_expr(iter, pending, subst)?; rewrite_generic_calls(b, pending, subst)?; }
        }
    }
    Ok(())
}

fn rewrite_generic_calls_expr(e: &mut Expr, pending: &mut Vec<(String, ir::IrType)>, subst: Option<ir::IrType>) -> Result<(), String> {
    match e {
        Expr::CallGeneric(name, ty, args) => {
            for a in args.iter_mut() { rewrite_generic_calls_expr(a, pending, subst)?; }
            let effective = if *ty == ir::IrType::TParam {
                subst.ok_or_else(|| format!("TParam type argument in call to {name} outside a generic function body"))?
            } else { *ty };
            pending.push((name.clone(), effective));
            let mangled = format!("{}.{}", name, ty_tag(effective));
            *e = Expr::Call(mangled, std::mem::take(args));
        }
        Expr::Bin(a, _, b) => { rewrite_generic_calls_expr(a, pending, subst)?; rewrite_generic_calls_expr(b, pending, subst)?; }
        Expr::Unary(_, x) => rewrite_generic_calls_expr(x, pending, subst)?,
        Expr::Index(a, i) => { rewrite_generic_calls_expr(a, pending, subst)?; rewrite_generic_calls_expr(i, pending, subst)?; }
        Expr::FieldAccess(o, _) => rewrite_generic_calls_expr(o, pending, subst)?,
        Expr::MethodCall(o, _, args) => { rewrite_generic_calls_expr(o, pending, subst)?; for a in args.iter_mut() { rewrite_generic_calls_expr(a, pending, subst)?; } }
        Expr::Call(_, args) | Expr::New(_, args) => for a in args.iter_mut() { rewrite_generic_calls_expr(a, pending, subst)?; },
        Expr::CallClosure(callee) => rewrite_generic_calls_expr(callee, pending, subst)?,
        Expr::Array(elems) => for a in elems.iter_mut() { rewrite_generic_calls_expr(a, pending, subst)?; },
        Expr::ObjectLiteral(_, fields) => for (_, v) in fields.iter_mut() { rewrite_generic_calls_expr(v, pending, subst)?; },
        Expr::Closure(body) => rewrite_generic_calls(body, pending, subst)?,
        Expr::Num(_) | Expr::UNum(_) | Expr::FNum(_) | Expr::Bool(_) | Expr::Str(_) | Expr::Var(_) => {}
    }
    Ok(())
}

fn subst_fun(f: &mut Fun, ty: ir::IrType) {
    for p in f.param_types.iter_mut() { if *p == ir::IrType::TParam { *p = ty; } }
    if f.return_type == ir::IrType::TParam { f.return_type = ty; }
    subst_stmts(&mut f.body, ty);
}

fn subst_stmts(stmts: &mut [Stmt], ty: ir::IrType) {
    for s in stmts {
        match s {
            Stmt::Let(_, ann, e) => { if *ann == Some(ir::IrType::TParam) { *ann = Some(ty); } subst_expr(e, ty); }
            Stmt::Assign(_, e) | Stmt::Expr(e) | Stmt::Return(e) => subst_expr(e, ty),
            Stmt::FieldAssign(o, _, e) => { subst_expr(o, ty); subst_expr(e, ty); }
            Stmt::IndexAssign(a, i, e) => { subst_expr(a, ty); subst_expr(i, ty); subst_expr(e, ty); }
            Stmt::If(c, y, n) => { subst_expr(c, ty); subst_stmts(y, ty); subst_stmts(n, ty); }
            Stmt::While(c, b) => { subst_expr(c, ty); subst_stmts(b, ty); }
            Stmt::For(init, c, u, b) => {
                subst_stmts(std::slice::from_mut(&mut **init), ty);
                subst_expr(c, ty);
                subst_stmts(std::slice::from_mut(&mut **u), ty);
                subst_stmts(b, ty);
            }
            Stmt::Block(b) => subst_stmts(b, ty),
            Stmt::Defer(b) => subst_stmts(b, ty),
            Stmt::ForOf(iter, _, b) => { subst_expr(iter, ty); subst_stmts(b, ty); }
        }
    }
}

fn subst_expr(e: &mut Expr, ty: ir::IrType) {
    match e {
        Expr::Bin(a, _, b) => { subst_expr(a, ty); subst_expr(b, ty); }
        Expr::Unary(_, x) => subst_expr(x, ty),
        Expr::Index(a, i) => { subst_expr(a, ty); subst_expr(i, ty); }
        Expr::FieldAccess(o, _) => subst_expr(o, ty),
        Expr::MethodCall(o, _, args) => { subst_expr(o, ty); for a in args.iter_mut() { subst_expr(a, ty); } }
        Expr::Call(_, args) | Expr::New(_, args) => for a in args.iter_mut() { subst_expr(a, ty); },
        Expr::Array(elems) => for a in elems.iter_mut() { subst_expr(a, ty); },
        Expr::ObjectLiteral(_, fields) => for (_, v) in fields.iter_mut() { subst_expr(v, ty); },
        Expr::Closure(body) => subst_stmts(body, ty),
        Expr::CallClosure(callee) => subst_expr(callee, ty),
        Expr::Num(_) | Expr::UNum(_) | Expr::FNum(_) | Expr::Bool(_) | Expr::Str(_) | Expr::Var(_) | Expr::CallGeneric(_, _, _) => {}
    }
}

/// Parse `nexa [build] [--debug] <source.ts> [-o executable]` arguments,
/// allowing `-o` (and its output path) to appear before the source file.
fn parse_cli_args(raw: &[String]) -> Result<(bool, String, String), String> {
    if raw.is_empty() { return Err("usage: nexa [build] [--debug] <source.ts> [-o executable]".into()); }
    let debug = raw.iter().any(|x| x == "--debug");
    let mut source: Option<String> = None;
    let mut out = "a.out".to_string();
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--debug" | "build" => {}
            "-o" => {
                i += 1;
                let value = raw.get(i).ok_or("missing output path after -o")?;
                out = value.clone();
            }
            x if x.starts_with('-') => {}
            x => {
                if source.is_none() {
                    source = Some(x.to_string());
                }
            }
        }
        i += 1;
    }
    let source = source.ok_or_else(|| "missing TypeScript source file".to_string())?;
    Ok((debug, source, out))
}

fn run() -> Result<(), String> {
    let raw: Vec<String> = env::args().skip(1).collect();
    let (debug, source, out) = parse_cli_args(&raw)?;
    let flat = modules::resolve_and_flatten(Path::new(&source))?;
    let (externs, clean) = extract_extern_blocks_named(&flat.code, &source)?;
    let swc_src = blank_defer_markers(&blank_unsafe_markers_named(&clean, &source)?)?;
    let (module, flat_base) = parse_swc_module_with_base(&swc_src, &source)?;
    checker::set_diagnostic_sources(flat.diagnostic_sources.iter().map(|(filename, source, offset)| {
        (filename.clone(), source.clone(), flat_base.saturating_add(*offset as u32))
    }).collect());
    let inferred_returns = check_module_with_externs(&module, &externs, &flat.namespaces)?;
    let (classes, interfaces, functions, globals) =
        lowering::lower(&module, flat_base, &clean, &externs, &flat.namespaces, &inferred_returns)?;
    let mut functions = monomorphize(functions)?;
    inject_global_init(&mut functions, &globals);
    let mut c = Compiler::new()?;
    c.register_class_layouts(&classes)?;
    c.register_interface_layouts(&interfaces)?;
    c.declare_externs(&externs)?;
    c.compile(&classes, &functions, &globals)?;
    let obj = c.m.finish();
    let build_temp = BuildTempDir::new()?;
    let objpath = build_temp.path.join("nexa.o");
    fs::write(&objpath, obj.emit().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let runtime_path = runtime_staticlib()?;
    let mut gcc = Command::new("gcc");
    gcc.arg(&objpath).arg(&runtime_path);
    if debug { gcc.arg("-g"); }
    gcc.args(["-lpthread", "-ldl", "-lm", "-o", &out]);
    let status = gcc.status().map_err(|e| e.to_string())?;
    if !status.success() { return Err("link failed".into()); }
    println!("built {out}{}", if debug { " (debug symbols enabled; source-line DWARF pending)" } else { "" });
    Ok(())
}

#[cfg(test)]
fn apply_inferred_return_types(functions: &mut [Fun], inferred: &HashMap<String, Ty>) {
    for function in functions {
        if let Some(ty) = inferred.get(&function.name) {
            function.return_type = ir::ty_to_ir(*ty);
        }
    }
}

#[cfg(test)]
mod safety_tests {
    use super::*;

    /// Path to the compiled Rust runtime staticlib shared by all tests.
    fn runtime_lib() -> &'static str {
        static PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        PATH.get_or_init(|| {
            runtime_staticlib()
                .expect("compile the embedded Rust runtime")
                .to_string_lossy()
                .into_owned()
        })
    }

    #[test]
    fn build_temp_directories_are_unique_and_cleaned_up() {
        let first = BuildTempDir::new().expect("first temp directory");
        let second = BuildTempDir::new().expect("second temp directory");
        assert_ne!(first.path, second.path);
        assert!(first.path.is_dir());
        assert!(second.path.is_dir());

        let first_path = first.path.clone();
        drop(first);
        assert!(!first_path.exists(), "dropped temp directory should be removed");
        assert!(second.path.is_dir(), "dropping one build dir must not affect another");
    }

    #[test]
    fn swc_accepts_optional_chaining_but_checker_rejects_it_before_lowering() {
        let source = r#"
            function main(): number {
                const value: string = "nexa";
                console.log(value?.length);
                return 0;
            }
            main();
        "#;
        let module = parse_swc_module(source, "optional-chaining.ts")
            .expect("SWC should accept optional chaining syntax");
        let error = checker::check_module(&module)
            .expect_err("the checker must reject an unsupported optional-chain AST");
        assert!(error.contains("unsupported expression"), "unexpected checker error: {error}");
        assert!(parse_typescript(source, "optional-chaining.ts").is_err());
    }

    #[test]
    fn checker_and_parser_errors_include_file_line_and_column() {
        let source = "function main(): number {\n  let value: number = \"oops\";\n  return 0;\n}\n";
        let error = parse_typescript(source, "main.ts").expect_err("string initializer must fail number checking");
        assert!(error.starts_with("main.ts:2:3: error: "), "expected location at the declaration on line 2, got: {error}");
        let dir = scratch_dir("located_type_error");
        let entry = write_module(&dir, "main.ts", source);
        let cli_error = build_error(&entry).expect_err("the normal build pipeline must preserve checker locations");
        assert!(cli_error.contains("main.ts:2:3: error: "), "build pipeline lost the source location: {cli_error}");

        let imported = write_module(&dir, "lib.ts", "export function broken(): number {\n  let value: number = \"oops\";\n  return 0;\n}\n");
        let imported_entry = write_module(&dir, "uses-lib.ts", "import { broken } from \"./lib.ts\";\nfunction main(): number { return broken(); }\n");
        let imported_error = build_error(&imported_entry).expect_err("an imported module's checker error must be rejected");
        assert!(imported_error.contains("lib.ts:2:3: error: "), "imported checker error points to the wrong file or location: {imported_error}");
        let _ = imported;

        let missing_import = write_module(&dir, "missing-import.ts", "import { value } from \"./absent.ts\";\nfunction main(): number { return 0; }\n");
        let missing_error = build_error(&missing_import).expect_err("a missing imported module must fail");
        assert!(missing_error.contains("missing-import.ts:1:1: error: cannot read module"), "missing-module error lost its import location: {missing_error}");

        let syntax_error = parse_typescript("function main(): number {\n  let value: = 3;\n  return 0;\n}\n", "broken.ts")
            .expect_err("malformed TypeScript must produce a syntax diagnostic");
        assert!(syntax_error.starts_with("broken.ts:2:"), "expected a source location for parser errors, got: {syntax_error}");
        assert!(syntax_error.contains(": error: TypeScript syntax error:"), "unexpected parser diagnostic: {syntax_error}");

        let extern_error = parse_typescript("function main(): number {\n  return 0;\n}\nextern \"C++\" { function f(): number; }\n", "extern.ts")
            .expect_err("unsupported extern ABI must be rejected");
        assert!(extern_error.starts_with("extern.ts:4:1: error: "), "expected extern location, got: {extern_error}");

        let unsafe_error = parse_typescript("function main(): number {\n  unsafe value;\n  return 0;\n}\n", "unsafe.ts")
            .expect_err("unsafe marker without a block must be rejected");
        assert!(unsafe_error.starts_with("unsafe.ts:2:3: error: "), "expected unsafe location, got: {unsafe_error}");

        let custom_parser_source = "function main(): number { return 0; }\n@\n";
        checker::set_diagnostic_source("custom-parser.ts", custom_parser_source, 0);
        let custom_parser_error = parse_nexa_with_externs_and_ns(custom_parser_source, &HashMap::new(), &HashMap::new())
            .expect_err("the Nexa lexer must reject unsupported characters");
        assert!(custom_parser_error.starts_with("custom-parser.ts:2:1: error: "), "custom parser diagnostic lost its token location: {custom_parser_error}");

        let parser_entry = write_module(&dir, "parser.ts", "function main(): number {\n  return 0\n}\n");
        assert_eq!(build_and_run(&parser_entry).expect("SWC automatic semicolon insertion should survive lowering"), "");

        let top_level_call = write_module(&dir, "top-level-call.ts", "let a: f64 = 2.06666666;\nstd.log(a);\n");
        let top_level_error = build_error(&top_level_call).expect_err("executable statements belong inside main");
        assert!(top_level_error.contains("top-level-call.ts:2:1: error:"), "top-level diagnostic should point to the statement: {top_level_error}");
    }

    #[test]
    fn checked_ast_lowering_preserves_syntax_and_rejects_unsupported_forms() {
        let dir = scratch_dir("checked_ast_lowering");
        let entry = write_module(&dir, "main.ts", "
            function main(): number {
              let message: string = 'checked AST'
              defer { std.log(2); }
              std.log(message)
              return 0
            }
        ");
        assert_eq!(build_and_run(&entry).expect("checked AST should lower"), "checked AST\n2\n");

        let unsafe_call = write_module(&dir, "unsafe.ts", r#"
            extern "C" { function malloc(size: i64): Pointer; }
            function main(): number {
              let p: Pointer = malloc(64);
              return 0;
            }
        "#);
        let error = build_error(&unsafe_call).expect_err("extern calls must still require unsafe");
        assert!(error.contains("unsafe") && error.contains("malloc"), "{error}");

        let initialized_field = write_module(&dir, "field.ts", r#"
            class Point { x: number = 7; }
            function main(): number { return 0; }
        "#);
        assert!(build_error(&initialized_field).is_err(), "unsupported field initializers must not be silently discarded");

        let (_, _, functions, _, _) = checked_lower_for_test(
            "function main(): number { unsafe { std.log(1); std.log(2); } return 0; }",
            "unsafe-block",
        );
        assert!(matches!(&functions[0].body[0], Stmt::Block(stmts) if stmts.len() == 2),
            "unsafe statement blocks must retain their scope in HIR");
    }

    #[test]
    fn inferred_scalar_class_and_pointer_returns_execute() {
        let dir = scratch_dir("inferred_return_values");
        let entry = write_module(&dir, "main.ts", r#"
            class Pair { x: number; constructor(x: number) { this.x = x; } }
            function giveNumber(x: number) { return x + 2; }
            function giveString(x: string) { return x; }
            function giveBoolean(x: boolean) { return x; }
            function giveFloat(x: f64) { return x; }
            function givePair(x: number) { return new Pair(x); }
            function givePointer(x: Pointer) { return x; }
            function nothing() { }
            function main(): number {
                console.log(giveNumber(3));
                console.log(giveString("ok"));
                console.log(giveBoolean(true));
                console.log(giveFloat(2.5));
                let pair: Pair = givePair(9);
                console.log(pair.x);
                nothing();
                return 0;
            }
        "#);
        assert_eq!(build_and_run(&entry).expect("inferred return types should compile"), "5\nok\ntrue\n2.5\n9\n");
    }

    #[test]
    fn inference_rejects_mismatches_recursion_and_fallthrough() {
        let cases = [
            ("function f() { if (true) { return 1; } return \"x\"; }", "return types disagree"),
            ("function f() { if (true) { return 1; } return true; }", "return types disagree"),
            ("function f() { if (true) { return; } return 1; }", "bare and value returns disagree"),
            ("function f() { return f(); }", "cannot infer return type of ‘f’: recursive"),
            ("function f() { return g(); } function g() { return f(); }", "cannot infer return type"),
            ("function f(flag: boolean) { if (flag) { return 1; } }", "may reach its end without returning"),
        ];
        for (body, expected) in cases {
            let source = format!("{body}\nfunction main(): number {{ return 0; }}\nmain();");
            let error = parse_typescript(&source, "inference-error.ts").expect_err("invalid inference must be rejected");
            assert!(error.contains(expected), "expected {expected:?}, got {error:?}");
        }
        let annotated_fallthrough = parse_typescript(
            "function f(flag: boolean): number { if (flag) { return 1; } }",
            "annotated-fallthrough.ts",
        ).expect_err("annotated non-void fallthrough must not silently return zero");
        assert!(annotated_fallthrough.contains("may reach its end without returning"));
        assert!(parse_typescript(
            "function f(): number { return f(); } function main(): number { return f(); }",
            "annotated-recursion.ts",
        ).is_ok());
        let arrow_error = parse_typescript(
            "function f(): () => number { return () => { return 1; }; }",
            "unannotated-arrow.ts",
        ).expect_err("arrow return annotations remain required");
        assert!(arrow_error.contains("explicit return type for closures"));
    }

    #[test]
    fn reachability_accepts_all_proven_non_fallthrough_paths() {
        let source = r#"
            extern "C" { function exit(code: i64): void; }
            function bothBranches(flag: boolean) {
              if (flag) { return 1; } else { return 2; }
            }
            function httpServer(flag: boolean) {
              while (true) {
                if (flag) { return 3; }
              }
            }
            function nestedLoop(flag: boolean) {
              while (true) {
                { if (flag) { return 4; } else { return 5; } }
              }
            }
            function earlyThenMore(flag: boolean) {
              if (flag) { return 6; }
              console.log(7);
              return 8;
            }
            function exitsOrReturns(flag: boolean) {
              if (flag) { return 9; }
              unsafe { exit(0); }
            }
            function main(): number { return 0; }
        "#;
        assert!(parse_typescript(source, "reachability.ts").is_ok());

        let conditional_loop = r#"
            function mayFallThrough(flag: boolean) {
                while (flag) { return 1; }
            }
            function main(): number { return 0; }
        "#;
        let error = parse_typescript(conditional_loop, "conditional-loop.ts")
            .expect_err("a conditional loop may execute zero times");
        assert!(error.contains("may reach its end without returning"), "unexpected error: {error}");
    }

    #[test]
    fn inferred_later_calls_and_bare_return_are_supported() {
        let dir = scratch_dir("inferred_later_call");
        let entry = write_module(&dir, "main.ts", r#"
            function main(): number { logLater(); console.log(later(4)); return 0; }
            function later(n: number) { return n + 1; }
            function logLater() { console.log("later"); }
        "#);
        assert_eq!(build_and_run(&entry).expect("later declaration should infer"), "later\n5\n");
    }

    #[test]
    fn inferred_closure_return_integrates_with_reference_counts() {
        let source = with_rc_extern(r#"
            function makeCounter() {
              let count: number = 0;
              return (): number => { count = count + 1; return count; };
            }
            function useCounter(): number {
              let counter = makeCounter();
              return counter();
            }
            function main(): number {
              std.log(useCounter());
              std.log(unsafe { nexa_live_closure_envs() });
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_inferred_return"), "1\n0\n");
    }

    #[test]
    fn inferred_void_main_keeps_zero_exit_code() {
        let dir = scratch_dir("inferred_void_main");
        let entry = write_module(&dir, "main.ts", "function main() { console.log(1); }");
        assert_eq!(build_and_run(&entry).expect("void main should run with success status"), "1\n");
    }

    #[test]
    fn inferred_export_is_shared_by_direct_and_namespace_import_calls() {
        let dir = scratch_dir("inferred_export");
        write_module(&dir, "lib.ts", "export function plusOne(n: number) { return n + 1; }");
        let entry = write_module(&dir, "main.ts", r#"
            import { plusOne } from "./lib.ts";
            import * as ns from "./lib.ts";
            function main(): number {
              console.log(plusOne(2));
              console.log(ns.plusOne(4));
              return 0;
            }
        "#);
        assert_eq!(build_and_run(&entry).expect("inferred export should resolve across imports"), "3\n5\n");
    }

    #[test]
    fn object_literal_return_without_target_type_is_rejected() {
        let err = parse_typescript(
            "function f() { return { x: 1 }; } function main(): number { return 0; }",
            "object-return.ts",
        ).expect_err("untyped object-literal returns have no concrete inferred type");
        assert!(err.contains("object literals are supported only"), "unexpected error: {err}");
    }

    #[test]
    fn inferred_signature_is_available_to_funcptr_and_extern_callback_checks() {
        let source = r#"
            extern "C" { function register_callback(callback: Pointer): void; }
            function callback(n: number) { return n + 1; }
            function main(): number {
              unsafe { register_callback(std.funcPtr("callback")); }
              return 0;
            }
        "#;
        let (externs, clean) = extract_extern_blocks(source).unwrap();
        let module = parse_swc_module(&blank_unsafe_markers(&clean).unwrap(), "funcptr-inferred.ts").unwrap();
        let inferred = check_module_with_externs(&module, &externs, &HashMap::new()).unwrap();
        assert_eq!(inferred.get("callback"), Some(&Ty::Number));
        let run_source = r#"
            function callback(n: number) { return n + 1; }
            function acceptCallback(callback: Pointer): number { return 0; }
            function main(): number {
              let ptr: Pointer = std.funcPtr("callback");
              return acceptCallback(ptr);
            }
        "#;
        let dir = scratch_dir("inferred_funcptr");
        let entry = write_module(&dir, "main.ts", run_source);
        assert_eq!(build_and_run(&entry).expect("funcPtr must use the inferred native signature"), "");
    }

    #[test]
    fn inferred_return_types_reach_codegen_and_match_explicit_annotations() {
        fn value_return_type(src: &str) -> ir::IrType {
            let (externs, clean) = extract_extern_blocks(src).unwrap();
            let module = parse_swc_module(&clean, "return-type-equivalence.ts").unwrap();
            let inferred = check_module_with_externs(&module, &externs, &HashMap::new()).unwrap();
            let (_, _, mut functions, _globals) = parse_nexa_with_externs_and_ns(&clean, &externs, &HashMap::new()).unwrap();
            apply_inferred_return_types(&mut functions, &inferred);
            functions.into_iter().find(|f| f.name == "value").expect("value function exists").return_type
        }
        let inferred = "function value() { return 7; } function main(): number { console.log(value()); return 0; }";
        let explicit = "function value(): number { return 7; } function main(): number { console.log(value()); return 0; }";
        assert_eq!(value_return_type(inferred), ir::IrType::Number);
        assert_eq!(value_return_type(explicit), ir::IrType::Number);
        let dir = scratch_dir("inference_equivalence");
        let inferred_path = write_module(&dir, "inferred.ts", inferred);
        let explicit_path = write_module(&dir, "explicit.ts", explicit);
        assert_eq!(build_and_run(&inferred_path).unwrap(), build_and_run(&explicit_path).unwrap());

        let inferred_all = r#"
            class Item { value: number; constructor(value: number) { this.value = value; } }
            function numberValue() { return 7; }
            function stringValue() { return "text"; }
            function booleanValue() { return true; }
            function floatValue(x: f64) { return x; }
            function classValue(x: number) { return new Item(x); }
            function pointerValue(x: Pointer) { return x; }
            function closureValue() { let count: number = 0; return (): number => { count = count + 1; return count; }; }
            function nothing() { }
            function main(): number {
              console.log(numberValue());
              console.log(stringValue());
              console.log(booleanValue());
              console.log(floatValue(2.5));
              let item: Item = classValue(9);
              console.log(item.value);
              let closure = closureValue();
              console.log(closure());
              nothing();
              return 0;
            }
        "#;
        let explicit_all = r#"
            class Item { value: number; constructor(value: number) { this.value = value; } }
            function numberValue(): number { return 7; }
            function stringValue(): string { return "text"; }
            function booleanValue(): boolean { return true; }
            function floatValue(x: f64): f64 { return x; }
            function classValue(x: number): Item { return new Item(x); }
            function pointerValue(x: Pointer): Pointer { return x; }
            function closureValue(): () => number { let count: number = 0; return (): number => { count = count + 1; return count; }; }
            function nothing(): void { }
            function main(): number {
              console.log(numberValue());
              console.log(stringValue());
              console.log(booleanValue());
              console.log(floatValue(2.5));
              let item: Item = classValue(9);
              console.log(item.value);
              let closure = closureValue();
              console.log(closure());
              nothing();
              return 0;
            }
        "#;
        let inferred_all_path = write_module(&dir, "all-inferred.ts", inferred_all);
        let explicit_all_path = write_module(&dir, "all-explicit.ts", explicit_all);
        assert_eq!(build_and_run(&inferred_all_path).unwrap(), build_and_run(&explicit_all_path).unwrap());
    }

    #[test]
    fn array_types_do_not_decay_to_any_before_lowering() {
        let source = r#"
            function take(xs: number[]): number {
                return xs[0];
            }
            function main(): number {
                const xs: number[] = new Array<number>(1);
                return take(xs);
            }
            main();
        "#;
        let module = parse_swc_module(source, "array-any.ts").expect("SWC parse");
        checker::check_module(&module).expect("number[] should pass the checker");
        let (_, _interfaces, functions, _globals) = parse_nexa(source).expect("parse nexa");
        assert_eq!(functions[0].param_types, vec![ir::IrType::NumberArray]);
        assert!(matches!(
            functions[1].body.first(),
            Some(Stmt::Let(_, Some(ir::IrType::NumberArray), Expr::New(name, args)))
                if name == "Array" && args.len() == 1
        ));
        assert!(!functions.iter().any(|f| {
            f.param_types.iter().any(|t| *t == ir::IrType::Any)
                || f.return_type == ir::IrType::Any
        }));
    }

    #[test]
    fn string_array_index_iteration_and_element_ownership() {
        let source = r#"
            extern "C" {
              function nexa_live_strings(): i64;
              function nexa_live_arrays(): i64;
            }
            function exercise(): void {
              let words: string[] = new Array<string>(2);
              words[0] = "first" + " item";
              words[1] = "second";
              let literal: string[] = ["literal", "values"];
              console.log(literal[1]);
              let saved: string = words[0];
              words[0] = "replacement";
              console.log(saved);
              console.log(words.length);
              for (const word of words) { console.log(word); }
            }
            function main(): number {
              exercise();
              console.log(unsafe { nexa_live_strings() });
              console.log(unsafe { nexa_live_arrays() });
              return 0;
            }
            main();
        "#;
        let (_, _, functions, _) = parse_nexa(source).expect("Nexa parse");
        assert!(functions.iter().flat_map(|f| &f.body).any(|stmt| matches!(stmt, Stmt::Let(_, Some(ir::IrType::StringArray), Expr::New(name, _)) if name == "Array<string>")));
        assert_eq!(build_and_run_prog_with_externs(source, "string-array"), "values\nfirst item\n2\nreplacement\nsecond\n0\n0\n");
    }

    #[test]
    fn array_length_tracks_exact_size_and_indexing_still_works() {
        // The acceptance contract for real length tracking: `new Array<number>(n)`
        // allocates exactly n zero-initialized elements and writes n into a length
        // header at array[-1]; `arr.length` reads that header; and the existing
        // arr[i] read/write path is completely unaffected (still indexes into the
        // same element buffer, at the same pointer).
        let source = r#"
            function main(): number {
              let arr: number[] = new Array<number>(3);
              arr[0] = 10;
              arr[1] = 20;
              arr[2] = 30;
              std.log(arr.length);
              std.log(arr[0]);
              std.log(arr[2]);
              return 0;
            }
            main();
        "#;
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("should parse sized array construction");
        let mut c = Compiler::new().expect("compiler init");
        c.declare_externs(&HashMap::new()).expect("no externs");
        c.compile(&classes, &functions, &[]).expect("compile array program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_array_length.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_array_length"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let output = Command::new("/tmp/nexa_test_array_length").output().unwrap();
        assert!(output.status.success(), "program must exit cleanly");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines, vec!["3", "10", "30"],
            "length must report the exact allocation size (3) and indexing must be unchanged (10, 30)");
    }

    #[test]
    fn array_bounds_and_allocation_errors_are_diagnosed() {
        let cases: &[(&str, &str, i32, &str)] = &[
            ("number_neg_read", "let a: number[] = new Array<number>(3); a[0] = 10; std.log(a[-1]);", 134, "array index -1 out of bounds (length 3)"),
            ("number_len_read", "let a: number[] = new Array<number>(3); a[0] = 10; std.log(a[3]);", 134, "array index 3 out of bounds (length 3)"),
            ("number_neg_write", "let a: number[] = new Array<number>(3); a[-1] = 9; std.log(a[0]);", 134, "array index -1 out of bounds (length 3)"),
            ("number_len_write", "let a: number[] = new Array<number>(3); a[3] = 9; std.log(a[0]);", 134, "array index 3 out of bounds (length 3)"),
            ("string_len_read", "let a: string[] = new Array<string>(2); a[0] = \"hi\"; std.log(a[2]);", 134, "array index 2 out of bounds (length 2)"),
            ("string_neg_write", "let a: string[] = new Array<string>(2); a[-1] = \"x\"; std.log(a[0]);", 134, "array index -1 out of bounds (length 2)"),
            ("f32_len_read", "let a: f32[] = new Array<f32>(2); a[0] = 1.5; std.log(a[2]);", 134, "array index 2 out of bounds (length 2)"),
            ("f32_neg_write", "let a: f32[] = new Array<f32>(2); a[-1] = 1.5; std.log(a[0]);", 134, "array index -1 out of bounds (length 2)"),
            ("negative_number_len", "let a: number[] = new Array<number>(-1); std.log(a.length);", 134, "negative array length"),
            ("negative_string_len", "let a: string[] = new Array<string>(-1); std.log(a.length);", 134, "negative array length"),
            ("negative_f32_len", "let a: f32[] = new Array<f32>(-5); std.log(a.length);", 134, "negative array length"),
            ("extreme_len", "let a: number[] = new Array<number>(9999999999999999); std.log(a.length);", 70, "out of memory allocating array"),
        ];
        for (tag, body, expected_code, expected_stderr) in cases {
            let source = format!("function main(): number {{\n  {body}\n  return 0;\n}}\nmain();\n");
            let exe = compile_prog_with_externs(&source, &format!("array_check_{tag}"));
            let output = Command::new(exe).output().unwrap();
            assert_eq!(output.status.code(), Some(*expected_code), "{tag}: unexpected exit status");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(expected_stderr), "{tag}: expected `{expected_stderr}` in stderr, got `{stderr}`");
        }
    }

    #[test]
    fn array_valid_elements_and_pointer_validation() {
        let source = r#"
            function main(): number {
              let nums: number[] = new Array<number>(3);
              nums[0] = 10;
              nums[2] = 30;
              let words: string[] = new Array<string>(2);
              words[0] = "first";
              words[1] = "last";
              let floats: f32[] = new Array<f32>(2);
              floats[0] = 1.5;
              floats[1] = 2.5;
              std.log(nums[0]);
              std.log(nums[2]);
              std.log(words[0]);
              std.log(words[1]);
              std.log(floats[0]);
              std.log(floats[1]);
              return 0;
            }
            main();
        "#;
        assert_eq!(
            build_and_run_prog_with_externs(source, "array_valid_bounds"),
            "10\n30\nfirst\nlast\n1.5\n2.5\n"
        );

        let dir = scratch_dir("array_pointer_validation");
        let c_source = dir.join("array_pointer_validation.c");
        let executable = dir.join("array_pointer_validation");
        fs::write(&c_source, r#"
            #include <stdint.h>
            #include <string.h>
            int64_t nexa_array_new(int64_t);
            int64_t nexa_string_array_new(int64_t);
            int64_t nexa_class_new(int64_t, int64_t);
            int64_t nexa_array_get(int64_t, int64_t);
            int64_t nexa_string_array_get(int64_t, int64_t);
            int64_t nexa_array_get_f32(int64_t, int64_t);
            void nexa_rc_dec(int64_t);
            int main(int argc, char **argv) {
                const char *mode = argc > 1 ? argv[1] : "";
                if (!strcmp(mode, "overflow")) { nexa_array_new(INT64_MAX); return 0; }
                if (!strcmp(mode, "overflow_string")) { nexa_string_array_new(INT64_MAX); return 0; }
                if (!strcmp(mode, "null")) { nexa_array_get(0, 0); return 0; }
                if (!strcmp(mode, "wrong_kind")) { int64_t obj = nexa_class_new(16, 0); nexa_array_get_f32(obj, 0); return 0; }
                if (!strcmp(mode, "wrong_kind_string")) { int64_t obj = nexa_class_new(16, 0); nexa_string_array_get(obj, 0); return 0; }
                if (!strcmp(mode, "wrong_kind_generic")) { int64_t obj = nexa_class_new(16, 0); nexa_array_get(obj, 0); return 0; }
                if (!strcmp(mode, "freed")) { int64_t a = nexa_array_new(2); nexa_rc_dec(a); nexa_array_get(a, 0); return 0; }
                return 0;
            }
        "#).unwrap();
        let status = Command::new("gcc")
            .arg(&c_source)
            .arg(runtime_lib())
            .arg("-o")
            .arg(&executable)
            .status()
            .unwrap();
        assert!(status.success(), "array pointer validation helper failed to compile");
        for (mode, expected) in [
            ("overflow", "array allocation size overflow"),
            ("overflow_string", "array allocation size overflow"),
            ("null", "nexa: null array"),
            ("wrong_kind", "invalid array pointer"),
            ("wrong_kind_string", "invalid array pointer"),
            ("wrong_kind_generic", "invalid array pointer"),
            ("freed", "invalid or already-released Nexa RC pointer"),
        ] {
            let output = Command::new(&executable).arg(mode).output().unwrap();
            assert_eq!(output.status.code(), Some(134), "{mode}: expected abort status 134");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(expected), "{mode}: expected `{expected}` in stderr, got `{stderr}`");
        }
    }

    #[test]
    fn unsized_array_literal_is_a_compile_error() {
        // The version precludes growable arrays, so an unsized `[]` must be
        // rejected at compile time rather than silently using a placeholder
        // capacity. Sized construction via `new Array<number>(n)` is required.
        let source = r#"
            function main(): number {
              let arr: number[] = [];
              arr[0] = 5;
              return 0;
            }
            main();
        "#;
        let (externs, clean) = extract_extern_blocks(source).expect("extract extern");
        let err = compile_with_externs(&clean, &externs).expect_err("unsized [] must be rejected");
        assert!(
            err.contains("unsized array literal") || err.contains("Array"),
            "should reject unsized [] with a helpful message, got: {err}"
        );
    }

    fn build_and_run_prog(source: &str, tag: &str) -> String {
        let (classes, _interfaces, functions, _globals, _) = checked_lower_for_test(source, tag);
        let mut c = Compiler::new().expect("compiler init");
        c.declare_externs(&HashMap::new()).expect("no externs");
        c.compile(&classes, &functions, &[]).expect("compile program");
        let obj = c.m.finish();
        let objpath = format!("/tmp/nexa_test_{tag}.o");
        fs::write(&objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([&objpath, runtime_lib(), "-o", &format!("/tmp/nexa_test_{tag}")])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let output = Command::new(format!("/tmp/nexa_test_{tag}")).output().unwrap();
        assert!(output.status.success(), "program must exit cleanly");
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn checked_lower_for_test(source: &str, tag: &str) -> (Vec<ClassDecl>, Vec<InterfaceDecl>, Vec<Fun>, Vec<GlobalDecl>, HashMap<String, ExternSig>) {
        let (externs, clean) = extract_extern_blocks(source).expect("extract externs");
        let swc_src = blank_defer_markers(&blank_unsafe_markers(&clean).expect("blank unsafe markers")).expect("blank defer markers");
        let (module, base) = parse_swc_module_with_base(&swc_src, &format!("{tag}.ts")).expect("SWC parse");
        let inferred = check_module_with_externs(&module, &externs, &HashMap::new()).expect("type check");
        let (classes, interfaces, functions, globals) =
            lowering::lower(&module, base, &clean, &externs, &HashMap::new(), &inferred).expect("lower checked AST");
        (classes, interfaces, functions, globals, externs)
    }

    fn compile_prog_with_externs(source: &str, tag: &str) -> String {
        compile_prog_with_externs_asan(source, tag, false)
    }

    fn compile_prog_with_externs_asan(source: &str, tag: &str, address_sanitizer: bool) -> String {
        let (classes, interfaces, functions, globals, externs) = checked_lower_for_test(source, tag);
        let mut c = Compiler::new().expect("compiler init");
        c.register_class_layouts(&classes).expect("class layouts");
        c.register_interface_layouts(&interfaces).expect("interface layouts");
        c.declare_externs(&externs).expect("declare externs");
        c.compile(&classes, &functions, &globals).expect("compile");
        let objpath = format!("/tmp/nexa_test_{tag}.o");
        fs::write(&objpath, c.m.finish().emit().expect("object emit")).expect("write object");
        let exe = format!("/tmp/nexa_test_{tag}");
        let mut gcc = Command::new("gcc");
        gcc.args(["-DNEXA_RC_DEBUG", "-DNEXA_TESTING"]);
        if address_sanitizer { gcc.arg("-fsanitize=address"); }
        let status = gcc.args([&objpath, runtime_lib(), "-o", &exe]).status().unwrap();
        assert!(status.success(), "gcc link failed");
        exe
    }

    fn build_and_run_prog_with_externs(source: &str, tag: &str) -> String {
        let exe = compile_prog_with_externs(source, tag);
        let output = Command::new(exe).output().unwrap();
        assert!(output.status.success(), "program failed: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn build_and_run_prog_with_externs_asan(source: &str, tag: &str) -> String {
        let exe = compile_prog_with_externs_asan(source, tag, true);
        let output = Command::new(exe).env("ASAN_OPTIONS", "detect_leaks=1:halt_on_error=1").output().unwrap();
        assert!(output.status.success(), "ASan program failed: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn gcc_address_sanitizer_available() -> bool {
        let dir = scratch_dir("asan_probe");
        let source = dir.join("probe.c");
        let executable = dir.join("probe");
        fs::write(&source, "int main(void) { return 0; }\n").unwrap();
        Command::new("gcc")
            .arg("-fsanitize=address")
            .arg(&source)
            .arg("-o")
            .arg(executable)
            .output()
            .is_ok_and(|output| output.status.success())
    }

    const RC_COUNTER_EXTERN: &str = r#"
        extern "C" {
          function nexa_live_closure_envs(): i64;
          function nexa_live_capture_cells(): i64;
          function nexa_live_strings(): i64;
          function nexa_live_arrays(): i64;
          function nexa_live_classes(): i64;
        }
    "#;

    fn with_rc_extern(body: &str) -> String {
        format!("{RC_COUNTER_EXTERN}\n{body}")
    }

    #[test]
    fn closure_environment_and_mutable_capture_reference_counts() {
        let source = with_rc_extern(r#"
            function makeCounter(): () => number {
              let count: number = 0;
              return (): number => { count = count + 1; return count; };
            }
            function useCounter(): number {
              let c = makeCounter();
              return c();
            }
            function main(): number {
              std.log(useCounter());
              std.log(unsafe { nexa_live_closure_envs() });
              let a = makeCounter();
              let b = makeCounter();
              std.log(a());
              std.log(a());
              std.log(b());
              std.log(unsafe { nexa_live_closure_envs() });
              let d = a;
              std.log(d());
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_acceptance"), "1\n0\n1\n2\n1\n2\n3\n");
    }

    #[test]
    fn closure_rc_stress_reassignment_returns_live_counts_to_zero() {
        let source = with_rc_extern(r#"
            function makeCounter(): () => number {
              let count: number = 0;
              return (): number => { count = count + 1; return count; };
            }
            function churn(): number {
              let c = makeCounter();
              let i: number = 0;
              while (i < 1000) {
                c = makeCounter();
                i = i + 1;
              }
              return 0;
            }
            function main(): number {
              churn();
              std.log(unsafe { nexa_live_closure_envs() });
              std.log(unsafe { nexa_live_capture_cells() });
              return 0;
            }
        "#);
        let output = if gcc_address_sanitizer_available() {
            build_and_run_prog_with_externs_asan(&source, "rc_stress_asan")
        } else {
            eprintln!("GCC AddressSanitizer runtime is unavailable; running RC stress without ASan");
            build_and_run_prog_with_externs(&source, "rc_stress")
        };
        assert_eq!(output, "0\n0\n");
    }

    #[test]
    fn string_and_array_rc_counts_return_to_zero_after_loop_churn() {
        let source = with_rc_extern(r#"
            function churn(): number {
              let i: number = 0;
              while (i < 200) {
                let a: string = "x" + "y";
                let b: string = a + "z";
                let xs: number[] = [i, i + 1, i + 2];
                let grown: number[] = new Array<number>(3);
                grown[0] = i;
                let total: number = 0;
                for (const v of [4, 5, 6]) { total = total + v; }
                i = i + 1;
              }
              return 0;
            }
            function main(): number {
              churn();
              std.log(unsafe { nexa_live_strings() });
              std.log(unsafe { nexa_live_arrays() });
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_string_array_churn"), "0\n0\n");
    }

    #[test]
    fn class_field_rc_counts_return_to_zero_after_loop_churn() {
        let source = with_rc_extern(r#"
            class Box {
              label: string;
              constructor(label: string) { this.label = label; }
              rename(label: string): void { this.label = label; }
            }
            function churn(): number {
              let kept: Box = new Box("start");
              let i: number = 0;
              while (i < 200) {
                kept.rename("label" + "x");
                let other: Box = new Box("y" + "z");
                i = i + 1;
              }
              return 0;
            }
            function main(): number {
              churn();
              std.log(unsafe { nexa_live_strings() });
              std.log(unsafe { nexa_live_classes() });
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_class_churn"), "0\n0\n");
    }

    #[test]
    fn nested_loops_and_string_iteration_release_every_iteration_value() {
        let source = with_rc_extern(r#"
            function churn(): number {
              let i: number = 0;
              while (i < 50) {
                for (let k = 0; k < 5; k = k + 1) {
                  let arr: number[] = [i, k];
                  let sum: number = 0;
                  for (const v of arr) { sum = sum + v; }
                }
                let text: string = "abc";
                let pieces: number = 0;
                for (const ch of text) {
                  let piece: string = ch + "!";
                  pieces = pieces + std.strlen(piece);
                }
                i = i + 1;
              }
              return 0;
            }
            function main(): number {
              churn();
              std.log(unsafe { nexa_live_strings() });
              std.log(unsafe { nexa_live_arrays() });
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_nested_loop_churn"), "0\n0\n");
    }

    #[test]
    fn temporary_operands_and_std_arguments_are_released() {
        let source = with_rc_extern(r#"
            function mk(): string { return "a" + "b"; }
            function cat(): string { return mk() + "c"; }
            function churn(): number {
              let i: number = 0;
              let total: number = 0;
              while (i < 100) {
                let ok: boolean = mk() == "ab";
                let s: string = cat() + mk();
                total = total + std.strlen(mk()) + std.strlen(cat() + "d");
                total = total + [7, 8, 9].length + [7, 8, 9][0];
                i = i + 1;
              }
              return total;
            }
            function main(): number {
              std.log(churn());
              std.log(unsafe { nexa_live_strings() });
              std.log(unsafe { nexa_live_arrays() });
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_temp_operands"), "1600\n0\n0\n");
    }

    #[test]
    fn rc_allocation_failures_exit_with_specific_diagnostics() {
        for (fail_after, allocation, tag) in [
            (0, "mutable capture cell", "rc_oom_cell"),
            (1, "closure environment", "rc_oom_env"),
            (2, "closure object", "rc_oom_closure"),
        ] {
            let source = format!(r#"
                extern "C" {{
                  function nexa_test_fail_alloc_after(successful_allocations: i64): void;
                }}
                function makeCounter(): () => number {{
                  let count: number = 0;
                  return (): number => {{ count = count + 1; return count; }};
                }}
                function main(): number {{
                  unsafe {{ nexa_test_fail_alloc_after({fail_after}); }}
                  let c = makeCounter();
                  std.log(c());
                  return 0;
                }}
            "#);
            let exe = compile_prog_with_externs(&source, tag);
            let output = Command::new(exe).output().unwrap();
            assert_eq!(output.status.code(), Some(70), "allocation failure should exit with status 70");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(&format!("nexa: out of memory allocating {allocation}")), "unexpected allocation diagnostic: {stderr}");
        }
    }

    #[test]
    fn rc_debug_registry_detects_double_decrement() {
        let dir = scratch_dir("rc_double_decrement");
        let source = dir.join("double_decrement.c");
        let executable = dir.join("double_decrement");
        fs::write(&source, r#"
            #include <stdint.h>
            #include <sys/resource.h>
            int64_t nexa_env_new(int64_t, int64_t);
            void nexa_rc_dec(int64_t);
            int main(void) {
                struct rlimit no_core = {0, 0};
                setrlimit(RLIMIT_CORE, &no_core);
                int64_t env = nexa_env_new(0, 0);
                nexa_rc_dec(env);
                nexa_rc_dec(env);
                return 0;
            }
        "#).unwrap();
        let status = Command::new("gcc")
            .arg("-DNEXA_RC_DEBUG")
            .arg(&source)
            .arg(runtime_lib())
            .arg("-o")
            .arg(&executable)
            .status()
            .unwrap();
        assert!(status.success(), "C RC diagnostic test failed to compile");
        let output = Command::new(executable).output().unwrap();
        assert!(!output.status.success(), "a second decrement of a freed env must be diagnosed");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("invalid or already-released Nexa RC pointer"), "missing double-decrement diagnostic: {stderr}");
    }

    #[test]
    fn returned_closure_outlives_creator() {
        let source = with_rc_extern(r#"
            function makeCounter(): () => number {
              let count: number = 0;
              return (): number => { count = count + 1; return count; };
            }
            function main(): number {
              let counter = makeCounter();
              std.log(unsafe { nexa_live_closure_envs() });
              std.log(counter());
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_returned"), "1\n1\n");
    }

    #[test]
    fn closure_locals_are_released_on_each_early_return_path() {
        let source = with_rc_extern(r#"
            function makeCounter(): () => number {
              let count: number = 0;
              return (): number => { count = count + 1; return count; };
            }
            function early(flag: boolean): number {
              let c = makeCounter();
              if (flag) { return 11; }
              return 22;
            }
            function main(): number {
              std.log(early(true));
              std.log(unsafe { nexa_live_closure_envs() });
              std.log(early(false));
              std.log(unsafe { nexa_live_closure_envs() });
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_early_return"), "11\n0\n22\n0\n");
    }

    #[test]
    fn immediately_called_closure_temporary_is_released() {
        let source = with_rc_extern(r#"
            function makeCounter(): () => number {
              let count: number = 0;
              return (): number => { count = count + 1; return count; };
            }
            function main(): number {
              std.log(makeCounter()());
              std.log(unsafe { nexa_live_closure_envs() });
              std.log(unsafe { nexa_live_capture_cells() });
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_temporary"), "1\n0\n0\n");
    }

    #[test]
    fn closure_reassignment_releases_previous_environment() {
        let source = with_rc_extern(r#"
            function makeCounter(): () => number {
              let count: number = 0;
              return (): number => { count = count + 1; return count; };
            }
            function main(): number {
              let c = makeCounter();
              c = makeCounter();
              std.log(unsafe { nexa_live_closure_envs() });
              std.log(unsafe { nexa_live_capture_cells() });
              std.log(c());
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_reassign"), "1\n1\n1\n");
    }

    #[test]
    fn copied_closure_return_transfers_one_live_owner() {
        let source = with_rc_extern(r#"
            function makeCounter(): () => number {
              let count: number = 0;
              return (): number => { count = count + 1; return count; };
            }
            function copyAndReturn(): () => number {
              let a = makeCounter();
              let b = a;
              return b;
            }
            function useReturned(): number {
              let returned = copyAndReturn();
              std.log(unsafe { nexa_live_closure_envs() });
              return returned();
            }
            function main(): number {
              std.log(useReturned());
              std.log(unsafe { nexa_live_closure_envs() });
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_copy_return"), "1\n1\n0\n");
    }

    #[test]
    fn closure_body_fallthrough_releases_its_local_closure() {
        let source = with_rc_extern(r#"
            function makeCounter(): () => number {
              let count: number = 0;
              return (): number => { count = count + 1; return count; };
            }
            function makeOuter(): () => number {
              return (): number => {
                let inner = makeCounter();
                std.log(inner());
              };
            }
            function main(): number {
              let outer = makeOuter();
              outer();
              std.log(unsafe { nexa_live_closure_envs() });
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_closure_fallthrough"), "1\n1\n");
    }

    #[test]
    fn returned_closure_survives_defer_reassignment() {
        let source = with_rc_extern(r#"
            function makeCounter(): () => number {
              let count: number = 0;
              return (): number => { count = count + 1; return count; };
            }
            function replaceBeforeExit(): () => number {
              let c = makeCounter();
              defer { c = makeCounter(); }
              return c;
            }
            function main(): number {
              let returned = replaceBeforeExit();
              std.log(unsafe { nexa_live_closure_envs() });
              std.log(returned());
              return 0;
            }
        "#);
        assert_eq!(build_and_run_prog_with_externs(&source, "rc_return_defer"), "1\n1\n");
    }

    #[test]
    fn defer_runs_lifo_on_all_function_returns() {
        let source = r#"
            function example(): number {
              std.log(1);
              defer { std.log(4); }
              defer { std.log(3); }
              std.log(2);
              return 0;
            }
            function conditional(flag: boolean): number {
              defer { std.log(999); }
              if (flag) { return 1; }
              return 2;
            }
            function main(): number {
              example();
              std.log(conditional(true));
              std.log(conditional(false));
              return 0;
            }
        "#;
        assert_eq!(
            build_and_run_prog(source, "defer_lifo"),
            "1\n2\n3\n4\n999\n1\n999\n2\n"
        );
    }

    #[test]
    fn defer_is_accepted_through_the_module_loader_and_runs() {
        let dir = scratch_dir("defer_module");
        let entry = write_module(&dir, "defer_entry.ts", r#"
            function cleanup(): number {
              let s: string = "defer" + "module";
              defer { std.log(std.strlen(s)); }
              return 0;
            }
            function main(): number {
              cleanup();
              return 0;
            }
            main();
        "#);
        let flat = crate::modules::resolve_and_flatten(&entry)
            .expect("the module loader must accept Nexa defer statements");
        assert!(flat.code.contains("defer"));
        assert_eq!(build_and_run(&entry).expect("defer program must compile and run"), "11\n");
    }

    fn build_and_run_prog_with_c(source: &str, c_source: &str, tag: &str) -> String {
        let (classes, _interfaces, functions, globals, externs) = checked_lower_for_test(source, tag);
        let mut c = Compiler::new().expect("compiler init");
        c.register_class_layouts(&classes).expect("register class layouts");
        c.declare_externs(&externs).expect("declare extern imports");
        c.compile(&classes, &functions, &globals).expect("compile program");
        let obj = c.m.finish();
        let objpath = format!("/tmp/nexa_test_{tag}.o");
        fs::write(&objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let cpath = format!("/tmp/nexa_test_{tag}_helpers.c");
        fs::write(&cpath, c_source).unwrap();
        let status = Command::new("gcc")
            .args([&objpath, runtime_lib(), &cpath, "-o", &format!("/tmp/nexa_test_{tag}")])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed (check C helper ABI/names)");
        let output = Command::new(format!("/tmp/nexa_test_{tag}")).output().unwrap();
        assert!(output.status.success(), "program must exit cleanly");
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn build_and_run_with_c(entry: &std::path::Path, c_source: &str) -> Result<String, String> {
        let flat = crate::modules::resolve_and_flatten(entry)?;
        let (externs, clean) = extract_extern_blocks(&flat.code)?;
        let swc_src = blank_defer_markers(&blank_unsafe_markers(&clean)?)?;
        let filename = entry.file_name().unwrap_or_default().to_string_lossy().to_string();
        let (module, flat_base) = parse_swc_module_with_base(&swc_src, &filename)?;
        checker::set_diagnostic_sources(flat.diagnostic_sources.iter().map(|(filename, source, offset)| {
            (filename.clone(), source.clone(), flat_base.saturating_add(*offset as u32))
        }).collect());
        let inferred = check_module_with_externs(&module, &externs, &flat.namespaces)?;
        let (classes, interfaces, functions, globals) =
            lowering::lower(&module, flat_base, &clean, &externs, &flat.namespaces, &inferred)?;
        let mut functions = monomorphize(functions)?;
        inject_global_init(&mut functions, &globals);
        let mut compiler = Compiler::new().map_err(|error| error.to_string())?;
        compiler.register_class_layouts(&classes)?;
        compiler.register_interface_layouts(&interfaces)?;
        compiler.declare_externs(&externs)?;
        compiler.compile(&classes, &functions, &globals)?;

        let temp = BuildTempDir::new()?;
        let object = temp.path.join("program.o");
        let helper = temp.path.join("helpers.c");
        let executable = temp.path.join("program");
        fs::write(&object, compiler.m.finish().emit().map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
        fs::write(&helper, c_source).map_err(|error| error.to_string())?;
        let status = Command::new("gcc")
            .args([object.as_os_str(), std::ffi::OsStr::new(runtime_lib()), helper.as_os_str(), std::ffi::OsStr::new("-pthread"), std::ffi::OsStr::new("-o"), executable.as_os_str()])
            .status().map_err(|error| error.to_string())?;
        if !status.success() { return Err("gcc link with C test helper failed".into()); }
        let output = Command::new(executable).output().map_err(|error| error.to_string())?;
        if !output.status.success() { return Err(format!("program failed: {}", String::from_utf8_lossy(&output.stderr))); }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    #[test]
    fn extern_struct_point_passed_and_returned_by_value_in_registers() {
        // Point is two i64 fields = 16 bytes, so both directions travel in the
        // System V integer registers: args a/b consume RDI..RCX, the result comes
        // back in RAX:RDX. scale() spreads a 1-eightbyte struct + a scalar.
        let source = r#"
            extern "C" {
              function nexa_abi_point_add(a: Point, b: Point): Point;
              function nexa_abi_point_scale(a: Point, s: i64): Point;
            }

            class Point {
              x: i64;
              y: i64;
              constructor(x: i64, y: i64) {
                this.x = x;
                this.y = y;
              }
              sum(): i64 {
                return this.x + this.y;
              }
            }

            function main(): i64 {
              let a: Point = new Point(1, 2);
              let b: Point = new Point(3, 4);
              let r: Point = unsafe { nexa_abi_point_add(a, b) };
              std.log(r.x);
              std.log(r.y);
              let s: Point = unsafe { nexa_abi_point_scale(new Point(2, 3), 10) };
              std.log(s.x);
              std.log(s.y);
              std.log(s.sum());
              return 0;
            }
            main();
        "#;
        let c_helpers = r#"
            #include <stdint.h>
            typedef struct { int64_t x, y; } Point;
            Point nexa_abi_point_add(Point a, Point b) {
                Point r = { a.x + b.x, a.y + b.y };
                return r;
            }
            Point nexa_abi_point_scale(Point a, int64_t s) {
                Point r = { a.x * s, a.y * s };
                return r;
            }
        "#;
        let out = build_and_run_prog_with_c(source, c_helpers, "abi_point");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["4", "6", "20", "30", "50"],
            "16-byte structs must be passed/returned via registers with correct field order");
    }

    #[test]
    fn extern_struct_larger_than_16_bytes_uses_stack_arg_and_sret_return() {
        // Big3 is three i64 fields = 24 bytes > 16: the arg is a MEMORY-class
        // stack copy (Cranelift StructArgument) and the result is delivered into
        // a hidden caller-allocated sret buffer (first GPR).
        let source = r#"
            extern "C" {
              function nexa_abi_big_sum(a: Big3): Big3;
            }

            class Big3 {
              a: i64;
              b: i64;
              c: i64;
              constructor(a: i64, b: i64, c: i64) {
                this.a = a;
                this.b = b;
                this.c = c;
              }
            }

            function main(): i64 {
              let r: Big3 = unsafe { nexa_abi_big_sum(new Big3(1, 2, 3)) };
              std.log(r.a);
              std.log(r.b);
              std.log(r.c);
              return 0;
            }
            main();
        "#;
        let c_helpers = r#"
            #include <stdint.h>
            typedef struct { int64_t a, b, c; } Big3;
            Big3 nexa_abi_big_sum(Big3 v) {
                Big3 r = { v.a + 100, v.b + 200, v.c + 300 };
                return r;
            }
        "#;
        let out = build_and_run_prog_with_c(source, c_helpers, "abi_big");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["101", "202", "303"],
            "24-byte structs must round-trip through the stack arg and sret return");
    }

    #[test]
    fn extern_struct_promoted_to_stack_when_register_window_is_exhausted() {
        // Six scalars consume all six System V GPRs (RDI..R9); the following
        // Point now has no register window left, so the whole struct must be
        // promoted to the stack (MEMORY class), then the trailing scalar too.
        let source = r#"
            extern "C" {
              function nexa_abi_gpr_exhaustion(a: i64, b: i64, c: i64, d: i64, e: i64, f: i64, p: Point, s: i64): Point;
            }

            class Point {
              x: i64;
              y: i64;
              constructor(x: i64, y: i64) {
                this.x = x;
                this.y = y;
              }
            }

            function main(): i64 {
              let r: Point = unsafe { nexa_abi_gpr_exhaustion(1, 2, 3, 4, 5, 6, new Point(7, 8), 9) };
              std.log(r.x);
              std.log(r.y);
              return 0;
            }
            main();
        "#;
        let c_helpers = r#"
            #include <stdint.h>
            typedef struct { int64_t x, y; } Point;
            Point nexa_abi_gpr_exhaustion(int64_t a, int64_t b, int64_t c, int64_t d, int64_t e, int64_t f, Point p, int64_t s) {
                Point r = { a + b, p.x + p.y + s };
                return r;
            }
        "#;
        let out = build_and_run_prog_with_c(source, c_helpers, "abi_exh");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["3", "24"],
            "struct must be stack-promoted once the 6 GPR registers are taken");
    }

    #[test]
    fn extern_struct_sret_consumes_first_gpr_and_pushes_later_args_to_stack() {
        // The 32-byte Quad return goes through a hidden sret buffer that sits in
        // the FIRST GPR (RDI). That hands the regular args only five GPRs, so
        // a..e get RSI/RDX/RCX/R8/R9 and f, the 16-byte Pair, and the trailing
        // scalar all spill to the stack. Every offset is exercised by values.
        let source = r#"
            extern "C" {
              function nexa_abi_sret_shifts(a: i64, b: i64, c: i64, d: i64, e: i64, f: i64, p: Pair, t: i64): Quad;
            }

            class Pair {
              x: i64;
              y: i64;
              constructor(x: i64, y: i64) {
                this.x = x;
                this.y = y;
              }
            }

            class Quad {
              a: i64;
              b: i64;
              c: i64;
              d: i64;
              constructor(a: i64, b: i64, c: i64, d: i64) {
                this.a = a;
                this.b = b;
                this.c = c;
                this.d = d;
              }
            }

            function main(): i64 {
              let r: Quad = unsafe { nexa_abi_sret_shifts(1, 2, 3, 4, 5, 6, new Pair(7, 8), 9) };
              std.log(r.a);
              std.log(r.b);
              std.log(r.c);
              std.log(r.d);
              return 0;
            }
            main();
        "#;
        let c_helpers = r#"
            #include <stdint.h>
            typedef struct { int64_t x, y; } Pair;
            typedef struct { int64_t a, b, c, d; } Quad;
            Quad nexa_abi_sret_shifts(int64_t a, int64_t b, int64_t c, int64_t d, int64_t e, int64_t f, Pair p, int64_t t) {
                Quad r = { a + b + c + d + e + f, p.x, p.y, t };
                return r;
            }
        "#;
        let out = build_and_run_prog_with_c(source, c_helpers, "abi_sret_shift");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["21", "7", "8", "9"],
            "sret must own RDI, leaving 5 GPRs so f, the struct, and t all go on the stack");
    }

    #[test]
    fn extern_struct_mixed_register_stack_and_trailing_scalar_after_large_struct() {
        // Quad return via sret (RDI); Pair is 16 bytes and takes RSI/RCX; the
        // 32-byte Quad arg is stack-passed in the middle; the trailing scalar
        // must still resume the register stream at RDX instead of wrongly being
        // glued onto the stack after the Quad.
        let source = r#"
            extern "C" {
              function nexa_abi_quad_sum(p: Pair, q: Quad, t: i64): Quad;
            }

            class Pair {
              x: i64;
              y: i64;
              constructor(x: i64, y: i64) {
                this.x = x;
                this.y = y;
              }
            }

            class Quad {
              a: i64;
              b: i64;
              c: i64;
              d: i64;
              constructor(a: i64, b: i64, c: i64, d: i64) {
                this.a = a;
                this.b = b;
                this.c = c;
                this.d = d;
              }
            }

            function main(): i64 {
              let r: Quad = unsafe { nexa_abi_quad_sum(new Pair(1, 2), new Quad(10, 20, 30, 40), 5) };
              std.log(r.a);
              std.log(r.b);
              std.log(r.c);
              std.log(r.d);
              return 0;
            }
            main();
        "#;
        let c_helpers = r#"
            #include <stdint.h>
            typedef struct { int64_t x, y; } Pair;
            typedef struct { int64_t a, b, c, d; } Quad;
            Quad nexa_abi_quad_sum(Pair p, Quad q, int64_t t) {
                Quad r = { p.x + t, p.y + q.b, q.c, q.d };
                return r;
            }
        "#;
        let out = build_and_run_prog_with_c(source, c_helpers, "abi_mixed");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["6", "22", "30", "40"],
            "large struct arg goes to the stack while adjacent scalars still use registers");
    }

    #[test]
    fn extern_struct_two_consecutive_large_struct_args_do_not_overlap_on_stack() {
        // Two 32-byte structs passed back-to-back are both MEMORY-class and must
        // land in distinct consecutive stack slots (offsets 0 and 32). Overlaps
        // or a wrong order swap the summed fields and change the result.
        let source = r#"
            extern "C" {
              function nexa_abi_two_quads(a: Quad, b: Quad): Quad;
            }

            class Quad {
              a: i64;
              b: i64;
              c: i64;
              d: i64;
              constructor(a: i64, b: i64, c: i64, d: i64) {
                this.a = a;
                this.b = b;
                this.c = c;
                this.d = d;
              }
            }

            function main(): i64 {
              let r: Quad = unsafe { nexa_abi_two_quads(new Quad(1, 2, 3, 4), new Quad(10, 20, 30, 40)) };
              std.log(r.a);
              std.log(r.b);
              std.log(r.c);
              std.log(r.d);
              return 0;
            }
            main();
        "#;
        let c_helpers = r#"
            #include <stdint.h>
            typedef struct { int64_t a, b, c, d; } Quad;
            Quad nexa_abi_two_quads(Quad a, Quad b) {
                Quad r = { a.a + b.a, a.b + b.b, a.c + b.c, a.d + b.d };
                return r;
            }
        "#;
        let out = build_and_run_prog_with_c(source, c_helpers, "abi_two_quads");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["11", "22", "33", "44"],
            "consecutive large struct args must occupy distinct stack slots in order");
    }

    #[test]
    fn extern_class_with_non_ffi_safe_field_is_rejected() {
        // Classes may cross an extern "C" boundary by value only when every
        // field is FFI-safe (number/boolean, each occupying one 8-byte slot).
        // A class carrying a string (pointer-tagged runtime type, not a
        // fixed-layout scalar) must be rejected in both directions.
        for kind in ["param", "return"] {
            let source = match kind {
                "param" => r#"
                    extern "C" {
                      function bump(p: Bad): void;
                    }
                    class Bad {
                      tag: string;
                    }
                "#,
                _ => r#"
                    extern "C" {
                      function read(): Bad;
                    }
                    class Bad {
                      tag: string;
                    }
                "#,
            };
            let (externs, clean) = extract_extern_blocks(source).expect("extract extern");
            let err = compile_with_externs(&clean, &externs)
                .expect_err("a class with a non-FFI-safe field must fail compilation");
            assert!(err.contains("non-integer field"), "{kind}: {err}");
            assert!(err.contains("Bad"), "{kind}: {err}");
        }
    }

    #[test]
    fn extern_class_not_declared_in_program_is_rejected() {
        // The struct type named in an extern signature must be a class declared
        // in the program (its field layout defines the C struct). A dangling
        // name must not silently fall back to a scalar signature.
        let source = r#"
            extern "C" {
              function poke(p: Ghost): void;
            }
        "#;
        let (externs, clean) = extract_extern_blocks(source).expect("extract extern");
        let err = compile_with_externs(&clean, &externs)
            .expect_err("an undeclared struct type must fail compilation");
        assert!(err.contains("Ghost"), "{err}");
    }

    #[test]
    fn for_of_array_desugars_to_indexed_loop() {
        // for (const x of arr) must reduce to the existing indexed for(;;): it
        // reads arr.length for the bound and arr[__i] for each element. Values
        // are summed, so wrong length/iteration yields a wrong total.
        let source = r#"
            function main(): number {
              let arr: number[] = new Array<number>(4);
              arr[0] = 10; arr[1] = 20; arr[2] = 30; arr[3] = 40;
              let total: number = 0;
              for (const x of arr) {
                total = total + x;
              }
              std.log(total);
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "forof_arr");
        assert_eq!(out.trim(), "100", "sum of 10+20+30+40 via for...of must be 100");
    }

    #[test]
    fn for_of_copies_array_in_order_and_tracks_length() {
        // for...of yanked into a fresh array must preserve element order and the
        // destination must report the same .length as the source. The bound read
        // (arr.length) and per-element index (arr[__i]) are shared with the
        // desugared for(;;); wrong ordering or a stale length changes the result.
        let source = r#"
            function main(): number {
              let src: number[] = new Array<number>(5);
              src[0] = 7; src[1] = 14; src[2] = 21; src[3] = 28; src[4] = 35;
              let dst: number[] = new Array<number>(5);
              let i: number = 0;
              for (const x of src) {
                dst[i] = x;
                i = i + 1;
              }
              std.log(dst.length);                        // 5
              std.log(dst[0]);                            // 7
              std.log(dst[1]);                            // 14
              std.log(dst[4]);                            // 35
              let sum: number = 0;
              for (const x of dst) {
                sum = sum + x;
              }
              std.log(sum);                               // 7+14+21+28+35 = 105
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "forof_copy");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["5", "7", "14", "35", "105"],
            "copy via for...of must preserve length, order, and sum 105");
    }

    #[test]
    fn array_literal_with_inline_elements() {
        // [e0, ..., en] must lower to the same fixed-size-header allocation as
        // new Array<number>(n): a length header (read via arr.length) at array[-1]
        // and each element stored in order via indexed stores. Reading the stored
        // elements shows correct element order and values; iterating with for...of
        // (which reads the same length header + elements) behaves identically.
        let source = r#"
            function main(): number {
              let arr: number[] = [10, 20, 30];
              std.log(arr.length); // 3
              std.log(arr[0]);     // 10
              std.log(arr[1]);     // 20
              std.log(arr[2]);     // 30

              let x: number = 5;
              let computed: number[] = [x, x + 1, x * 2];
              std.log(computed[0]); // 5
              std.log(computed[1]); // 6
              std.log(computed[2]); // 10

              let total: number = 0;
              for (const v of [1, 2, 3]) {
                total = total + v;
              }
              std.log(total);       // 6
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "arrlit");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["3", "10", "20", "30", "5", "6", "10", "6"],
            "inline array literals must store elements in order with a correct length header");
    }

    #[test]
    fn for_of_string_desugars_to_strlen_charat_loop() {
        // for (const ch of s) must reduce to std.strlen(s) for the bound and
        // std.charAt(s, __i) for each element. Counting the chars of a string
        // exercises the strlen bound; extracting chars exercises charAt.
        let source = r#"
            function main(): number {
              let count: number = 0;
              for (const ch of "hello") {
                count = count + 1;
              }
              std.log(count);
              let chsum: string = "";
              for (const ch of "ab") {
                chsum = chsum + ch;
              }
              std.log(chsum);
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "forof_str");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["5", "ab"],
            "for...of over a string must count 5 chars and rebuild \"ab\" from charAt");
    }

    #[test]
    fn std_strlen_reports_byte_length() {
        let source = r#"
            function main(): number {
              std.log(std.strlen(""));
              std.log(std.strlen("hello"));
              std.log(std.strlen("a\x00b"));
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "strlen");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["0", "5", "3"],
            "strlen must read the stored length header (byte-accurate, not NUL-truncated): 0, 5, and 3 for \"a\\x00b\"");
    }

    #[test]
    fn concat_str_counts_embedded_nuls_in_result_length() {
        // Concatenating a string containing an embedded NUL must carry the full
        // byte length through the header, not truncate at the NUL. This is the
        // core regression the length-header work fixes: previously the result
        // would report its length as 1 (scanning stopped at the first NUL).
        let source = r#"
            function main(): number {
              std.log(std.strlen("foo" + "\x00" + "bar"));
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "concat_nul");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["7"],
            "concat must keep the embedded-NUL byte in the concatenated length: expected 7");
    }

    #[test]
    fn std_net_sockaddr_in_binds_socket() {
        // Some sandboxes deny socket creation. In that case, assert the negative
        // socket result is printed as a number and skip only the bind assertion.
        // Where sockets are available, bind must still succeed on an ephemeral port.
        let dir = scratch_dir("stdnet");
        let entry = write_module(&dir, "main.ts", r#"
            import * as net from "std/net";

            function main(): number {
              let fd: number = unsafe { net.socket(2, 1, 0) };
              std.log(fd);
              if (fd < 0) { return 0; }
              let addr: Pointer = net.sockaddrIn(0, 0);
              let bound: number = unsafe { net.bind(fd, addr, 16) };
              std.log(bound);
              unsafe { net.close(fd); }
              return 0;
            }
        "#);
        let out = build_and_run(&entry).expect("std/net program must compile and run");
        let lines: Vec<&str> = out.lines().collect();
        let fd: i64 = lines.first().expect("socket result should be logged").parse()
            .expect("socket result must be a printed number");
        if fd < 0 {
            assert_eq!(lines.len(), 1, "bind must not run when socket creation fails");
            eprintln!("skipping bind assertion: socket() is unavailable in this environment");
        } else {
            assert_eq!(lines.get(1), Some(&"0"),
                "std/net sockaddrIn+socket+bind must bind successfully (return 0)");
            assert_eq!(lines.len(), 2, "expected socket result and successful bind result");
        }
    }

    #[test]
    fn std_net_loopback_covers_socket_options_listen_accept_send_recv_and_close() {
        let dir = scratch_dir("stdnet_full");
        let entry = write_module(&dir, "main.ts", r#"
            import * as net from "std/net";
            import * as mem from "std/mem";
            extern "C" {
              function nexa_test_port(fd: i64): i64;
              function nexa_test_start_client(port: i64): i64;
              function nexa_test_join_client(): i64;
              function nexa_test_set_int(ptr: Pointer, value: i64): void;
            }

            function main(): number {
              let server: number = net.socket(2, 1, 0);
              if (server < 0) { std.log(server); return 0; }
              let option: Pointer = mem.alloc(4);
              unsafe { nexa_test_set_int(option, 1); }
              std.log(net.setSockOpt(server, 1, 2, option, 4));
              mem.dealloc(option);

              let address: Pointer = net.sockaddrIn(0, 0);
              std.log(net.bind(server, address, 16));
              mem.dealloc(address);
              std.log(net.listen(server, 1));
              let port: number = unsafe { nexa_test_port(server) };
              unsafe { nexa_test_start_client(port); }

              let client: number = net.accept(server);
              let buffer: Pointer = mem.alloc(16);
              let received: number = net.recv(client, buffer, 4, 0);
              std.log(received);
              std.log(std.fromCString(buffer, received));
              let response: Pointer = std.toCString("pong");
              std.log(net.send(client, response, 4, 0));
              std.log(net.close(client));
              std.log(net.close(server));
              mem.dealloc(buffer);
              std.log(unsafe { nexa_test_join_client() });
              return 0;
            }

            main();
        "#);
        let helper = r#"
            #include <arpa/inet.h>
            #include <pthread.h>
            #include <stdint.h>
            #include <string.h>
            #include <sys/socket.h>
            #include <unistd.h>

            static pthread_t client_thread;
            static int client_result = -1;
            static void *client_main(void *argument) {
                int port = (int)(intptr_t)argument;
                int fd = socket(AF_INET, SOCK_STREAM, 0);
                if (fd < 0) return (void *)(intptr_t)-1;
                struct sockaddr_in address = {0};
                address.sin_family = AF_INET;
                address.sin_port = htons((uint16_t)port);
                address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
                if (connect(fd, (struct sockaddr *)&address, sizeof(address)) != 0) { close(fd); return (void *)(intptr_t)-2; }
                if (send(fd, "ping", 4, 0) != 4) { close(fd); return (void *)(intptr_t)-3; }
                char response[4];
                if (recv(fd, response, sizeof(response), MSG_WAITALL) != 4 || memcmp(response, "pong", 4) != 0) { close(fd); return (void *)(intptr_t)-4; }
                close(fd);
                return 0;
            }
            int64_t nexa_test_port(int64_t raw_fd) {
                struct sockaddr_in address;
                socklen_t size = sizeof(address);
                if (getsockname((int)raw_fd, (struct sockaddr *)&address, &size) != 0) return -1;
                return (int64_t)ntohs(address.sin_port);
            }
            int64_t nexa_test_start_client(int64_t port) {
                return (int64_t)pthread_create(&client_thread, NULL, client_main, (void *)(intptr_t)port);
            }
            int64_t nexa_test_join_client(void) {
                void *result = NULL;
                if (pthread_join(client_thread, &result) != 0) return -5;
                client_result = (int)(intptr_t)result;
                return client_result;
            }
            void nexa_test_set_int(int64_t raw_ptr, int64_t value) {
                *(int *)(uintptr_t)raw_ptr = (int)value;
            }
        "#;
        let output = build_and_run_with_c(&entry, helper).expect("std/net loopback exchange should compile and run");
        let lines: Vec<&str> = output.lines().collect();
        if lines.len() == 1 && lines[0].parse::<i64>().is_ok_and(|fd| fd < 0) {
            eprintln!("skipping full std/net loopback assertions: socket() is unavailable in this environment");
            return;
        }
        assert_eq!(lines, vec!["0", "0", "0", "4", "ping", "4", "0", "0", "0"]);
    }

    #[test]
    fn std_log_prints_negative_i64_values_without_string_heuristics() {
        let dir = scratch_dir("negative_log");
        let entry = write_module(&dir, "main.ts", r#"
            let globalNegative: number = -777;
            class BoxedNumber {
              value: number;
              constructor(value: number) { this.value = value; }
            }
            function negativeReturn(): number { return -91; }
            function main(): number {
              std.log(-1);
              std.log(2 - 5);
              std.log(-999999);
              std.log(-9223372036854775807 - 1);
              std.log(9223372036854775807);

              let localNegative: number = -12;
              std.log(localNegative);
              std.log(globalNegative);

              let boxed: BoxedNumber = new BoxedNumber(-31);
              std.log(boxed.value);
              let values: number[] = new Array<number>(1);
              values[0] = -44;
              std.log(values[0]);

              std.log(negativeReturn());
              let returned: number = negativeReturn();
              std.log(returned);
              std.log(-5);
              std.log("string after negative");
              return 0;
            }
        "#);
        let out = build_and_run(&entry).expect("negative-number logging must compile and run");
        assert_eq!(out, concat!(
            "-1\n-3\n-999999\n-9.22337203685478e+18\n9.22337203685478e+18\n",
            "-12\n-777\n-31\n-44\n-91\n-91\n-5\nstring after negative\n"
        ));
    }

    #[test]
    fn number_is_f64_and_integer_types_keep_full_width() {
        let dir = scratch_dir("number_f64_integer_widths");
        let entry = write_module(&dir, "main.ts", r#"
            class Measurement {
              value: number;
              constructor(value: number) { this.value = value; }
            }

            function half(value: number): number { return value / 2; }

            function main(): number {
              let whole: number = 7;
              let fraction: number = 0.5;
              std.log(whole + fraction);
              std.log(-2.75);
              std.log(-9223372036854775808);
              std.log(half(3));
              let values: number[] = new Array<number>(1);
              values[0] = 1.25;
              std.log(values[0]);
              let measurement: Measurement = new Measurement(-4.5);
              std.log(measurement.value);

              let signedMax: i64 = 9223372036854775807;
              let signedMin: i64 = -9223372036854775808;
              let unsignedMax: u64 = 18446744073709551615;
              let smallUnsigned: u64 = 9;
              let unsignedAsNumber: number = smallUnsigned;
              let largeUnsignedAsNumber: number = unsignedMax;
              std.log(signedMax);
              std.log(signedMin);
              std.log(unsignedMax);
              std.log(unsignedAsNumber);
              std.log(largeUnsignedAsNumber);
              return 0;
            }
        "#);
        assert_eq!(build_and_run(&entry).expect("f64 number and exact integer cases should compile"),
            "7.5\n-2.75\n-9.22337203685478e+18\n1.5\n1.25\n-4.5\n9223372036854775807\n-9223372036854775808\n18446744073709551615\n9\n1.84467440737096e+19\n");
    }

    #[test]
    fn std_log_rejects_dynamically_typed_any_values() {
        let err = stdlib::check_call(
            stdlib::StdOp::Log,
            1,
            &[Ty::Any],
            None,
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect_err("std.log must require a statically known output type");
        assert!(err.contains("std.log does not accept Any"), "unexpected error: {err}");
    }

    #[test]
    fn std_process_fork_child_and_parent_both_log_then_wait() {
        // The bundled std/process module's fork hands back 0 to the child and
        // the child's PID to the parent. Both must log their line; "child
        // exited" (after wait) must come last. The first two lines may appear
        // in either order due to real process scheduling. nexa_process_exit
        // flushes so the child's own buffered output survives the
        // (fully-buffered, piped) capture.
        let dir = scratch_dir("procfork");
        let entry = write_module(&dir, "main.ts", r#"
            import * as proc from "std/process";

            function main(): number {
              let pid: number = unsafe { proc.fork() };
              if (pid == 0) {
                std.log("child running");
                unsafe { proc.exit(0); }
                return 0;
              } else {
                std.log("parent waiting");
                let status: number = unsafe { proc.wait(pid) };
                std.log("child exited");
                return 0;
              }
            }
        "#);
        let out = build_and_run(&entry).expect("std/process program must compile and run");
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines.contains(&"child running"), "child must log 'child running', got {lines:?}");
        assert!(lines.contains(&"parent waiting"), "parent must log 'parent waiting', got {lines:?}");
        assert_eq!(lines.last().copied(), Some("child exited"),
            "'child exited' must be the last line (after wait), got {lines:?}");
    }

    #[test]
    fn namespace_import_calls_flat_functions() {
        // `import * as ns from "./file.ts"` must resolve `ns.double(x)` against
        // the flat top-level function name, so calls compile and run normally.
        let dir = scratch_dir("nsmath");
        write_module(&dir, "math.ts", r#"
            export function double(x: number): number {
              return x * 2;
            }
        "#);
        let entry = write_module(&dir, "main.ts", r#"
            import * as math from "./math.ts";

            function main(): number {
              std.log(math.double(21));
              std.log(math.double(math.double(5)));
              return 0;
            }
        "#);
        let out = build_and_run(&entry).expect("namespace import program must compile and run");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["42", "20"], "namespace calls must resolve to flat functions, got {lines:?}");
    }

    #[test]
    fn std_mem_alloc_and_dealloc_acceptance() {
        let source = r#"
            import * as mem from "std/mem";

            function main(): number {
              let p: Pointer = mem.alloc(64);
              mem.dealloc(p);
              std.log(1);
              return 0;
            }

            main();
        "#;
        let dir = scratch_dir("std_mem");
        let entry = write_module(&dir, "main.ts", source);
        let out = build_and_run(&entry).expect("std/mem program must compile and run");
        assert_eq!(out, "1\n", "std/mem alloc/dealloc acceptance output");
    }

    #[test]
    fn std_fs_binary_and_text_helpers_and_monotonic_time() {
        let dir = scratch_dir("std_fs_time");
        let data_path = dir.join("payload.bin");
        let text_path = dir.join("message.txt");
        let missing_path = dir.join("missing.txt");
        let source = format!(r#"
            import * as fs from "std/fs";
            import * as clock from "std/time";

            function main(): number {{
              let start: number = clock.nowMs();
              let end: number = clock.nowMs();
              if (end < start) {{ return 1; }}

              let data: Pointer = std.toCString("abc");
              let first: Buffer = new fs.Buffer(data, 3);
              std.log(fs.writeFile("{}", first));
              let suffixData: Pointer = std.toCString("d");
              let suffix: Buffer = new fs.Buffer(suffixData, 1);
              std.log(fs.appendFile("{}", suffix));
              let bytes: Buffer = fs.readFile("{}");
              std.log(bytes.length);
              std.log(std.fromCString(bytes.data, bytes.length) == "abcd");
              fs.freeBuffer(bytes);

              std.log(fs.writeTextFile("{}", "hello"));
              std.log(fs.appendTextFile("{}", " world"));
              std.log(fs.exists("{}"));
              std.log(fs.readTextFile("{}"));
              std.log(fs.exists("{}"));

              let converted: Buffer = fs.bufferFromString("hello");
              std.log(converted.length);
              let convertedText: string = std.fromCString(converted.data, converted.length);
              std.log(convertedText);
              fs.freeBuffer(converted);
              let emptyConverted: Buffer = fs.bufferFromString("");
              std.log(emptyConverted.length);
              fs.freeBuffer(emptyConverted);
              std.log(fs.remove("{}"));
              std.log(fs.exists("{}"));
              std.log(fs.remove("{}"));
              return 0;
            }}

            main();
        "#, data_path.display(), data_path.display(), data_path.display(), text_path.display(), text_path.display(), text_path.display(), text_path.display(), missing_path.display(), text_path.display(), text_path.display(), missing_path.display());
        let entry = write_module(&dir, "main.ts", &source);
        assert_eq!(build_and_run(&entry).expect("std/fs and std/time should compile and run"),
            "3\n1\n4\ntrue\n5\n6\ntrue\nhello world\nfalse\n5\nhello\n0\ntrue\nfalse\nfalse\n");
    }

    #[test]
    fn std_process_exec1_and_exec2_replace_child_process() {
        let dir = scratch_dir("std_process_exec");
        let exec1 = write_module(&dir, "exec1.ts", r#"
            import * as proc from "std/process";
            function main(): number {
              let pid: number = proc.fork();
              if (pid == 0) {
                std.process.exec1("true");
                return 99;
              }
              std.log(proc.wait(pid));
              return 0;
            }
        "#);
        assert_eq!(build_and_run(&exec1).expect("exec1 child should replace itself with true"), "0\n");

        let exec2 = write_module(&dir, "exec2.ts", r#"
            function main(): number {
              std.process.exec2("echo", "nexa-exec2-ok");
              return 99;
            }
        "#);
        assert_eq!(build_and_run(&exec2).expect("exec2 should replace the process with echo"), "nexa-exec2-ok\n");
    }

    #[test]
    fn std_process_args_and_env_return_owned_strings() {
        let dir = scratch_dir("std_process_args_env");
        let entry = write_module(&dir, "main.ts", r#"
            import * as proc from "std/process";
            function main(): number {
              let args: string[] = proc.args();
              std.log(args.length);
              std.log(args[0]);
              std.log(args[1]);
              std.log(proc.env("NEXA_PROCESS_TEST_KEY", "missing"));
              std.log(proc.env("NEXA_PROCESS_TEST_UNSET", "fallback"));
              return 0;
            }
        "#);
        let output = build_and_run_with_args(
            &entry,
            &["alpha", "beta"],
            &[("NEXA_PROCESS_TEST_KEY", "present")],
        ).expect("process args/env should compile and run");
        assert_eq!(output, "2\nalpha\nbeta\npresent\nfallback\n");
    }

    #[test]
    fn std_process_run_captures_binary_streams_and_exit_code() {
        let dir = scratch_dir("std_process_run");
        let entry = write_module(&dir, "main.ts", r#"
            import * as process from "std/process";
            function main(): number {
              let result: ProcessResult = process.run("/bin/sh", ["-c", "printf child-out; printf child-err >&2; exit 7"]);
              std.log(result.exitCode);
              std.log(result.stdout.length);
              std.log(result.stderr.length);
              std.log(std.fromCString(result.stdout.data, result.stdout.length));
              std.log(std.fromCString(result.stderr.data, result.stderr.length));
              process.freeResult(result);
              return 0;
            }
        "#);
        assert_eq!(build_and_run(&entry).expect("process.run should compile and execute"), "7\n9\n9\nchild-out\nchild-err\n");
    }

    #[test]
    fn std_process_spawn_wait_and_environment() {
        let dir = scratch_dir("std_process_spawn");
        let entry = write_module(&dir, "main.ts", r#"
            import * as process from "std/process";
            function main(): number {
              std.log(process.env("NEXA_PROCESS_CHILD_ENV", "fallback"));
              std.log(process.env("NEXA_PROCESS_TEST_MISSING", "fallback"));
              let result = process.run("/bin/sh", ["-c", "printf %s \"$1\"; printf %s \"$NEXA_PROCESS_CHILD_ENV\" >&2; exit 23", "sh", "hello world"]);
              std.log(result.exitCode);
              std.log(std.fromCString(result.stdout.data, result.stdout.length));
              std.log(std.fromCString(result.stderr.data, result.stderr.length));
              process.freeResult(result);
              let child = process.spawn("/bin/sh", ["-c", "exit 41"]);
              std.log(child.wait());
              std.log(child.wait());
              let empty: string[] = new Array<string>(0);
              let missing = process.spawn("/nexa-no-such-executable-82475", empty);
              std.log(missing.wait());
              let failed = process.run("/nexa-no-such-executable-82475", empty);
              std.log(failed.exitCode);
              std.log(std.fromCString(failed.stderr.data, failed.stderr.length));
              process.freeResult(failed);
              return 0;
            }
        "#);
        let output = build_and_run_with_environment(
            &entry, &[], &[("NEXA_PROCESS_CHILD_ENV", "inherited value")],
            &["NEXA_PROCESS_TEST_MISSING"],
        ).expect("spawn, wait and environment should work");
        assert_eq!(output, "inherited value\nfallback\n23\nhello world\ninherited value\n41\n41\n127\n127\nnexa: exec failed\n\n");
    }

    #[test]
    fn std_process_run_drains_both_large_streams() {
        let dir = scratch_dir("std_process_large");
        let entry = write_module(&dir, "main.ts", r#"
            import * as process from "std/process";
            function main(): number {
              let result = process.run("/bin/sh", ["-c", "(head -c 131072 /dev/zero) & (head -c 131072 /dev/zero >&2) & wait"]);
              std.log(result.exitCode);
              std.log(result.stdout.length);
              std.log(result.stderr.length);
              process.freeResult(result);
              return 0;
            }
        "#);
        assert_eq!(build_and_run(&entry).expect("large output should be drained"), "0\n131072\n131072\n");
    }

    #[test]
    fn std_process_free_result_unmaps_output_buffers() {
        let dir = scratch_dir("std_process_unmap");
        let entry = write_module(&dir, "main.ts", r#"
            import * as process from "std/process";
            import * as mem from "std/mem";
            function main(): number {
              let result = process.run("/bin/sh", ["-c", "printf output"]);
              let base: Pointer = std.ptrAdd(result.stdout.data, -16);
              let residency: Pointer = mem.alloc(1);
              process.freeResult(result);
              // Linux mincore returns -ENOMEM for an unmapped page.
              std.log(std.syscall(27, std.ptrToNum(base), 1, std.ptrToNum(residency), 0, 0, 0));
              mem.dealloc(residency);
              return 0;
            }
        "#);
        assert_eq!(build_and_run(&entry).expect("process buffers should be unmapped"), "-12\n");
    }

    #[test]
    fn namespace_import_class_instantiation() {
        // `new ns.Class(...)` must map to the flat top-level class name.
        let dir = scratch_dir("nsclass");
        write_module(&dir, "widget.ts", r#"
            export class Widget {
              value: number;
              constructor(value: number) {
                this.value = value;
              }
              get(): number {
                return this.value;
              }
            }
        "#);
        let entry = write_module(&dir, "main.ts", r#"
            import * as widgets from "./widget.ts";

            function main(): number {
              let w = new widgets.Widget(7);
              std.log(w.get());
              return 0;
            }
        "#);
        let out = build_and_run(&entry).expect("namespace class program must compile and run");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["7"], "namespace class must instantiate and run, got {lines:?}");
    }

    #[test]
    fn namespace_import_rejects_missing_member() {
        let dir = scratch_dir("nsmiss");
        write_module(&dir, "math.ts", r#"
            export function double(x: number): number { return x * 2; }
        "#);
        let entry = write_module(&dir, "main.ts", r#"
            import * as math from "./math.ts";
            function main(): number { return math.triple(2); }
        "#);
        build_error(&entry).expect_err("calling a non-exported namespace member must be rejected");
    }

    #[test]
    fn namespace_import_rejects_bare_specifier() {
        let dir = scratch_dir("nsbare");
        let entry = write_module(&dir, "main.ts", r#"
            import * as math from "math";
            function main(): number { return 0; }
        "#);
        build_error(&entry).expect_err("bare (non-relative, non-`std/`) import specifiers must be rejected");
    }

    #[test]
    fn namespace_import_rejects_missing_extension() {
        let dir = scratch_dir("nsext");
        write_module(&dir, "math.ts", r#"
            export function double(x: number): number { return x * 2; }
        "#);
        let entry = write_module(&dir, "main.ts", r#"
            import * as math from "./math";
            function main(): number { return 0; }
        "#);
        build_error(&entry).expect_err("imports lacking an explicit `.ts` extension must be rejected");
    }

    #[test]
    fn namespace_import_reserved_alias_std() {
        let dir = scratch_dir("nsstd");
        write_module(&dir, "math.ts", r#"
            export function double(x: number): number { return x * 2; }
        "#);
        let entry = write_module(&dir, "main.ts", r#"
            import * as std from "./math.ts";
            function main(): number { return 0; }
        "#);
        build_error(&entry).expect_err("the `std` alias is reserved for built-in intrinsics");
    }

    #[test]
    fn namespace_import_alias_conflicts_with_top_level() {
        let dir = scratch_dir("nscwash");
        write_module(&dir, "math.ts", r#"
            export function double(x: number): number { return x * 2; }
        "#);
        let entry = write_module(&dir, "main.ts", r#"
            import * as math from "./math.ts";
            function math(): number { return 0; }
            function main(): number { return 0; }
        "#);
        build_error(&entry).expect_err("a namespace alias that clashes with a top-level declaration must be rejected");
    }

    #[test]
    fn namespace_import_unknown_std_module() {
        let dir = scratch_dir("nsunknown");
        let entry = write_module(&dir, "main.ts", r#"
            import * as zed from "std/nonexistent";
            function main(): number { return 0; }
        "#);
        build_error(&entry).expect_err("an unknown `std/<name>` module must be rejected with available modules listed");
    }

    #[test]
    fn std_process_pipe_returns_two_distinct_fds() {
        // pipe() must hand back a pointer to two real, distinct, non-negative
        // file descriptors (read at index 0, write at index 1).
        let source = r#"
            function main(): number {
              let p: Pointer = unsafe { std.process.pipe() };
              let readFd: number = std.process.pipeReadFd(p);
              let writeFd: number = std.process.pipeWriteFd(p);
              std.log(readFd);
              std.log(writeFd);
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "std_process_pipe");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "expected two fd lines, got {lines:?}");
        let read_fd: i64 = lines[0].parse().expect("read fd must be a number");
        let write_fd: i64 = lines[1].parse().expect("write fd must be a number");
        assert!(read_fd >= 0 && write_fd >= 0, "fds must be non-negative, got {lines:?}");
        assert_ne!(read_fd, write_fd, "read and write fds must be distinct, got {lines:?}");
    }

    #[test]
    fn std_charat_extracts_one_character_string() {
        // std.charAt returns a NEW one-character Nexa string (no separate char
        // type). Verifying its own length is 1 and its content matches.
        let source = r#"
            function main(): number {
              std.log(std.charAt("hello", 0));
              std.log(std.charAt("hello", 2));
              std.log(std.strlen(std.charAt("hi", 1)));
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "charat");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["h", "l", "1"],
            "charAt must return h, l, and a length-1 string");
    }

    #[test]
    fn class_counter_compiles_and_runs() {
        let source = r#"
            class Counter {
                count: number;
                constructor() {
                    this.count = 0;
                }
                increment(): number {
                    this.count = this.count + 1;
                    return this.count;
                }
            }
            function main(): number {
                let a = new Counter();
                let b = new Counter();
                console.log(a.increment());
                console.log(a.increment());
                console.log(b.increment());
                console.log(a.increment());
                return 0;
            }
            main();
        "#;
        parse_typescript(source, "class-counter.ts").expect("type checker should accept classes");
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle classes");
        assert_eq!(classes.len(), 1, "should parse one class");
        assert_eq!(classes[0].name, "Counter");
        assert_eq!(classes[0].fields.len(), 1);
        assert_eq!(classes[0].fields[0].0, "count");
        assert!(!functions.is_empty(), "should have main function");

        let mut c = Compiler::new().expect("compiler init");
        c.compile(&classes, &functions, &[]).expect("compile classes and methods");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_class.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_class"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let output = Command::new("/tmp/nexa_test_class").output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines, vec!["1", "2", "1", "3"],
            "instances a and b must have independent storage");
    }

    #[test]
    fn extern_malloc_free_acceptance_compiles_and_runs() {
        let source = r#"
            extern "C" {
              function malloc(size: i64): Pointer;
              function free(ptr: Pointer): void;
            }

            function main(): number {
              let p: Pointer = unsafe { malloc(64) };
              unsafe { free(p); }
              console.log(1);
              return 0;
            }
        "#;
        parse_typescript(source, "extern-acceptance.ts")
            .expect("type checker should accept extern declarations and unsafe blocks");
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle extern/unsafe");
        assert!(classes.is_empty());
        let (externs, _) = extract_extern_blocks(source).expect("extract extern signatures");
        assert_eq!(externs.len(), 2);
        assert_eq!(externs["malloc"].params, vec![Ty::I64]);
        assert_eq!(externs["malloc"].ret, Ty::Pointer);
        assert_eq!(externs["free"].ret, Ty::Void);

        let mut c = Compiler::new().expect("compiler init");
        c.declare_externs(&externs).expect("declare extern imports");
        c.compile(&classes, &functions, &[]).expect("compile extern program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_extern.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_extern"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed: malloc/free must resolve against libc");
        let output = Command::new("/tmp/nexa_test_extern").output().unwrap();
        assert!(output.status.success(), "program must exit cleanly after malloc/free");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines, vec!["1"], "expected the acceptance program to print 1");
    }

    #[test]
    fn extern_call_outside_unsafe_is_compile_time_error() {
        let source = r#"
            extern "C" {
              function malloc(size: i64): Pointer;
            }

            function main(): number {
              let p: Pointer = malloc(64);
              return 0;
            }
            main();
        "#;
        parse_typescript(source, "extern-negative.ts")
            .expect("the SWC-level checker accepts the plain call shape; unsafe enforcement happens at lowering");
        let err = parse_nexa(source)
            .expect_err("calling an extern function outside unsafe must fail compilation");
        assert!(err.contains("malloc"), "error should name the extern function: {err}");
        assert!(err.contains("unsafe"), "error should mention the unsafe requirement: {err}");
    }

    #[test]
    fn std_log_and_std_in_compiles_and_runs() {
        use std::io::Write as _;
        use std::process::Stdio;
        let source = r#"
            function main(): number {
              std.log("enter your name:");
              let name: string = std.in();
              std.log("hello, " + name);
              return 0;
            }
        "#;
        parse_typescript(source, "std-hello.ts")
            .expect("type checker should accept std.log/std.in without unsafe");
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle the std namespace");
        assert!(matches!(
            functions[0].body.first(),
            Some(Stmt::Expr(Expr::Call(n, _))) if n == "std.log"
        ));
        assert!(functions[0].body.iter().any(|s| matches!(
            s,
            Stmt::Let(_, Some(ir::IrType::String), Expr::Call(n, args)) if n == "std.in" && args.is_empty()
        )));

        let mut c = Compiler::new().expect("compiler init");
        c.compile(&classes, &functions, &[]).expect("compile std program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_std.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_std"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let mut child = Command::new("/tmp/nexa_test_std")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"nexa\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines, vec!["enter your name:", "hello, nexa"],
            "std.in must return the line without its trailing newline");
    }

    #[test]
    fn generic_functions_monomorphize_compile_and_run() {
        let source = r#"
            function identity<T>(x: T): T {
              return x;
            }
            function main(): number {
              std.log(identity<number>(5));
              std.log(identity<string>("hello"));
              std.log(identity<boolean>(true));
              return 0;
            }
        "#;
        parse_typescript(source, "generic.ts").expect("type checker should accept generic functions with explicit instantiation");
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle generic declarations and call sites");
        assert_eq!(functions[0].type_param.as_deref(), Some("T"));
        assert!(matches!(
            functions[0].param_types.as_slice(),
            [ir::IrType::TParam]
        ));
        assert!(matches!(
            functions[1].body.first(),
            Some(Stmt::Expr(Expr::Call(log, args))) if log == "std.log"
            && matches!(args.first(), Some(Expr::CallGeneric(n, ir::IrType::Number, _)) if n == "identity")
        ));
        let mono = monomorphize(functions).expect("monomorphize should instantiate all used generics");
        assert!(mono.iter().all(|f| f.type_param.is_none()), "no generic declarations may survive monomorphization");
        assert!(mono.iter().all(|f| !f.param_types.iter().any(|t| *t == ir::IrType::TParam) && f.return_type != ir::IrType::TParam),
            "every TParam slot must be substituted before codegen");
        for mangled in ["identity.number", "identity.string", "identity.boolean"] {
            assert!(mono.iter().any(|f| f.name == mangled), "expected instance {mangled}");
        }
        assert_eq!(mono.len(), 4, "one main plus three distinct instantiations, deduplicated");

        let mut c = Compiler::new().expect("compiler init");
        c.compile(&classes, &mono, &[]).expect("compile monomorphized program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_generic.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_generic"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let output = Command::new("/tmp/nexa_test_generic").output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines, vec!["5", "hello", "true"],
            "each monomorphized instance must preserve value and tag through identity<T>");
    }

    #[test]
    fn generic_call_requires_explicit_instantiation() {
        let source = r#"
            function identity<T>(x: T): T {
              return x;
            }
            function main(): number {
              std.log(identity(5));
              return 0;
            }
        "#;
        let err = parse_typescript(source, "generic-bad.ts")
            .err()
            .expect("calling a generic function without type arguments must be a compile-time error");
        assert!(err.contains("requires an explicit type instantiation"), "unexpected error: {err}");
    }

    #[test]
    fn bounded_generic_accepts_matching_class_and_rejects_other_types() {
        let source = r#"
            class Point {
              x: number;
              constructor(x: number) { this.x = x; }
            }
            function readX<T extends Point>(value: T): number {
              return value.x;
            }
            function main(): number {
              std.log(readX<Point>(new Point(7)));
              return 0;
            }
        "#;
        parse_typescript(source, "bounded-generic.ts").expect("matching class must satisfy generic bound");
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser must consume extends in generic declarations");
        let mono = monomorphize(functions).expect("bounded generic must monomorphize");
        let mut c = Compiler::new().expect("compiler init");
        c.compile(&classes, &mono, &[]).expect("bounded generic code must compile");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_bounded_generic.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc").args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_bounded_generic"]).status().unwrap();
        assert!(status.success(), "gcc link failed");
        let output = Command::new("/tmp/nexa_test_bounded_generic").output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).lines().collect::<Vec<_>>(), vec!["7"]);

        let bad = source.replace("readX<Point>(new Point(7))", "readX<number>(7)");
        let err = parse_typescript(&bad, "bounded-generic-bad.ts").expect_err("number must not satisfy Point bound");
        assert!(err.contains("does not satisfy bound"), "unexpected error: {err}");
    }

    #[test]
    fn std_parse_number_reads_piped_line_and_adds_one() {
        use std::io::Write as _;
        use std::process::Stdio;
        let source = r#"
            function main(): number {
              std.log("enter a number:");
              let raw: string = std.in();
              let n: number = std.parseNumber(raw);
              std.log(n + 1);
              return 0;
            }
        "#;
        parse_typescript(source, "parse-number.ts").expect("type checker should accept std.parseNumber");
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle std.parseNumber");
        assert!(functions[0].body.iter().any(|s| matches!(
            s,
            Stmt::Let(_, Some(ir::IrType::Number), Expr::Call(n, args)) if n == "std.parseNumber" && args.len() == 1
        )));

        let mut c = Compiler::new().expect("compiler init");
        c.compile(&classes, &functions, &[]).expect("compile parseNumber program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_parsenum.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_parsenum"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let mut child = Command::new("/tmp/nexa_test_parsenum")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"41\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines, vec!["enter a number:", "42"],
            "echo \"41\" | ./a.out must print 42");
    }

    #[test]
    fn std_parse_number_aborts_on_invalid_input() {
        use std::io::Write as _;
        use std::process::Stdio;
        let source = r#"
            function main(): number {
              std.log("enter a number:");
              let raw: string = std.in();
              let n: number = std.parseNumber(raw);
              std.log(n + 1);
              return 0;
            }
        "#;
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle std.parseNumber");
        let mut c = Compiler::new().expect("compiler init");
        c.compile(&classes, &functions, &[]).expect("compile parseNumber program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_parsenum_bad.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_parsenum_bad"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let mut child = Command::new("/tmp/nexa_test_parsenum_bad")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"not a number\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success(),
            "invalid input must fail-fast abort, not return silently");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("parseNumber"), "expected a clear parseNumber error on stderr, got: {stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stdout.lines().any(|l| l == "1"),
            "must not fall back to 0 (which would print 0 + 1)");
    }

    #[test]
    fn class_string_field_compiles_and_runs() {
        let source = r#"
            class Person {
                name: string;

                constructor(n: string) {
                    this.name = n;
                }

                greet(): string {
                    return "hello, " + this.name;
                }
            }

            function main(): number {
                let p = new Person("nexa");
                let q = new Person("codex");
                console.log(p.greet());
                console.log(q.greet());
                console.log(p.name);
                return 0;
            }
            main();
        "#;
        parse_typescript(source, "class-string-field.ts").expect("type checker should accept string fields");
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle string fields");
        assert_eq!(classes.len(), 1, "should parse one class");
        assert_eq!(classes[0].name, "Person");
        assert_eq!(classes[0].fields.len(), 1);
        assert_eq!(classes[0].fields[0].0, "name");
        assert_eq!(classes[0].fields[0].1, ir::IrType::String);

        let mut c = Compiler::new().expect("compiler init");
        c.compile(&classes, &functions, &[]).expect("compile classes and methods");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_string_field.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_string_field"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let output = Command::new("/tmp/nexa_test_string_field").output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines, vec!["hello, nexa", "hello, codex", "nexa"],
            "p and q must hold independent, non-aliased string field values");
    }

    #[test]
    fn pointer_field_and_to_cstring_acceptance_compiles_and_runs() {
        let source = r#"
            class Widget {
              handle: Pointer;
              constructor(h: Pointer) {
                this.handle = h;
              }
            }

            extern "C" {
              function malloc(size: i64): Pointer;
              function free(ptr: Pointer): void;
              function puts(s: Pointer): i64;
            }

            function main(): number {
              let p: Pointer = unsafe { malloc(64) };
              let w = new Widget(p);
              unsafe { free(w.handle); }

              let msg: string = "hello from nexa";
              unsafe { puts(std.toCString(msg)); }

              std.log(1);
              return 0;
            }
        "#;
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle Pointer fields and std.toCString");
        assert_eq!(classes.len(), 1, "should parse Widget class");
        assert_eq!(classes[0].name, "Widget");
        assert_eq!(classes[0].fields.len(), 1);
        assert_eq!(classes[0].fields[0].0, "handle");
        assert_eq!(classes[0].fields[0].1, ir::IrType::Pointer);

        let (externs, _) = extract_extern_blocks(source).expect("extract extern signatures");
        assert_eq!(externs.len(), 3);
        assert_eq!(externs["malloc"].params, vec![Ty::I64]);
        assert_eq!(externs["malloc"].ret, Ty::Pointer);
        assert_eq!(externs["free"].params, vec![Ty::Pointer]);
        assert_eq!(externs["free"].ret, Ty::Void);
        assert_eq!(externs["puts"].params, vec![Ty::Pointer]);
        assert_eq!(externs["puts"].ret, Ty::I64);

        let mut c = Compiler::new().expect("compiler init");
        c.declare_externs(&externs).expect("declare extern imports");
        c.compile(&classes, &functions, &[]).expect("compile pointer field + toCString program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_pointer_field.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_pointer_field"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed: puts/malloc/free must resolve against libc");
        let output = Command::new("/tmp/nexa_test_pointer_field").output().unwrap();
        assert!(output.status.success(), "program must exit cleanly");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines, vec!["hello from nexa", "1"],
            "puts must print the C string, and std.log must print 1");
    }

    #[test]
    fn from_cstring_roundtrip_copies_not_aliases() {
        // Round-trip: toCString -> fromCString must reproduce the exact bytes,
        // and fromCString must COPY (not alias). Overwriting the aliased source
        // buffer through the Pointer must not change the copied string, which
        // stays valid and concatenable for normal reference-counted ownership.
        let source = r#"
            function main(): number {
              let original: string = "he" + "llo";
              let asPtr: Pointer = std.toCString(original);
              let back: string = std.fromCString(asPtr, 5);
              std.store8(asPtr, 88);
              std.log(back);
              std.log(back + " world");
              return 0;
            }
        "#;
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle std.fromCString");
        let mut c = Compiler::new().expect("compiler init");
        c.compile(&classes, &functions, &[]).expect("compile fromCString program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_from_cstring.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_from_cstring"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let output = Command::new("/tmp/nexa_test_from_cstring").output().unwrap();
        assert!(output.status.success(), "program must exit cleanly");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines, vec!["hello", "hello world"],
            "fromCString must copy the buffer so it is unaffected by later writes to the source, and remain concatenable");
    }

    #[test]
    fn from_cstring_preserves_embedded_nuls_with_explicit_length() {
        // fromCString takes an explicit length and does a raw byte copy, so a
        // buffer with embedded NUL bytes (like a recv() result) must not be
        // truncated. Writes all 5 bytes of "a\0b\0c" and checks them exactly.
        let source = r#"
            extern "C" {
              function write(fd: i64, buf: Pointer, n: i64): i64;
            }
            function main(): number {
              let blob: string = "a\x00b\x00c";
              let p: Pointer = std.toCString(blob);
              let s: string = std.fromCString(p, 5);
              unsafe { write(1, std.toCString(s), 5); }
              return 0;
            }
        "#;
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle \\x00 escapes and std.fromCString");
        let (externs, _) = extract_extern_blocks(source).expect("extract extern signatures");
        let mut c = Compiler::new().expect("compiler init");
        c.declare_externs(&externs).expect("declare extern imports");
        c.compile(&classes, &functions, &[]).expect("compile embedded-nul fromCString program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_from_cstring_nul.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_from_cstring_nul"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed: write must resolve against libc");
        let output = Command::new("/tmp/nexa_test_from_cstring_nul").output().unwrap();
        assert!(output.status.success(), "program must exit cleanly");
        assert_eq!(output.stdout, vec![b'a', 0x00, b'b', 0x00, b'c'],
            "explicit-length fromCString must preserve embedded NUL bytes in order");
    }

    #[test]
    fn string_eq_compares_content_not_pointer_identity() {
        // The case literal-only testing would silently miss: the compiler
        // DEDUPLICATES identical string literals to the same buffer, so "a==b"
        // over two equal literals passes even under pointer-identity equality.
        // Only comparing a runtime-built (concatenated) string against a
        // literal -- which live at different addresses -- can detect that ==
        // must compare bytes, not pointers.
        let source = r#"
            function main(): number {
              let a: string = "Hello, " + "World!";
              let b: string = "Hello, World!";
              if (a == b) {
                std.log("concat equals literal: correct");
              } else {
                std.log("BUG: same content reported unequal");
              }
              return 0;
            }
        "#;
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle string concat and ==");
        let mut c = Compiler::new().expect("compiler init");
        c.declare_externs(&HashMap::new()).expect("no externs");
        c.compile(&classes, &functions, &[]).expect("compile string == program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_str_eq.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_str_eq"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let output = Command::new("/tmp/nexa_test_str_eq").output().unwrap();
        assert!(output.status.success(), "program must exit cleanly");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("concat equals literal: correct"),
            "equal string content must compare equal regardless of pointer identity, got: {stdout}");
    }

    #[test]
    fn string_eq_distinguishes_different_content() {
        // Guard that the content fix does not collapse to "everything equal":
        // truly different bytes must still report != .
        let source = r#"
            function main(): number {
              let a: string = "Hello, " + "World!";
              let b: string = "Hello, Tiold!";
              if (a == b) {
                std.log("BUG: different content reported equal");
              } else {
                std.log("correctly distinguished");
              }
              return 0;
            }
        "#;
        let (classes, _interfaces, functions, _globals) = parse_nexa(source).expect("parser should handle string concat and ==");
        let mut c = Compiler::new().expect("compiler init");
        c.declare_externs(&HashMap::new()).expect("no externs");
        c.compile(&classes, &functions, &[]).expect("compile string == program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_str_eq_neq.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_str_eq_neq"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let output = Command::new("/tmp/nexa_test_str_eq_neq").output().unwrap();
        assert!(output.status.success(), "program must exit cleanly");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("correctly distinguished"),
            "different string content must NOT compare equal, got: {stdout}");
    }


    #[test]
    fn funcptr_valid_acceptance_compiles_and_runs() {
        let source = r#"
            extern "C" {
              function puts(s: Pointer): number;
            }

            function greet(): number {
              return 42;
            }

            function main(): number {
              let ptr = std.funcPtr("greet");
              std.log(1);
              return 0;
            }
        "#;
        let (externs, clean) = extract_extern_blocks(source).expect("extract extern");
        let (classes, _interfaces, functions, _globals) = parse_nexa_with_externs(&clean, &externs).expect("parse funcPtr program");
        let mut c = Compiler::new().expect("compiler init");
        c.declare_externs(&externs).expect("declare externs");
        c.compile(&classes, &functions, &[]).expect("compile funcPtr program");
        let obj = c.m.finish();
        let objpath = "/tmp/nexa_test_funcptr.o";
        fs::write(objpath, obj.emit().map_err(|e| e.to_string()).unwrap()).unwrap();
        let status = Command::new("gcc")
            .args([objpath, runtime_lib(), "-o", "/tmp/nexa_test_funcptr"])
            .status()
            .unwrap();
        assert!(status.success(), "gcc link failed");
        let output = Command::new("/tmp/nexa_test_funcptr").output().unwrap();
        assert!(output.status.success(), "program must exit cleanly");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout.trim(), "1", "must print 1");
    }

    #[test]
    fn funcptr_rejects_closure_at_compile_time() {
        let source = r#"
            function main(): number {
              let counter = 0;
              let f = (): number => { counter = counter + 1; return 0; };
              let ptr = std.funcPtr("f");
              return 0;
            }
        "#;
        let (externs, clean) = extract_extern_blocks(source).expect("extract extern");
        let err = compile_with_externs(&clean, &externs).unwrap_err();
        assert!(
            err.contains("closure") || err.contains("std.funcPtr"),
            "should reject closure, got: {err}"
        );
    }

    #[test]
    fn funcptr_rejects_unknown_function_at_compile_time() {
        let source = r#"
            function main(): number {
              let ptr = std.funcPtr("does_not_exist");
              return 0;
            }
        "#;
        let (externs, clean) = extract_extern_blocks(source).expect("extract extern");
        let err = compile_with_externs(&clean, &externs).unwrap_err();
        assert!(
            err.contains("unknown function"),
            "should reject unknown function, got: {err}"
        );
    }

    #[test]
    fn funcptr_rejects_non_literal_argument_at_compile_time() {
        let source = r#"
            function main(): number {
              let name = "main";
              let ptr = std.funcPtr(name);
              return 0;
            }
        "#;
        let (externs, clean) = extract_extern_blocks(source).expect("extract extern");
        let err = compile_with_externs(&clean, &externs).unwrap_err();
        assert!(
            err.contains("string literal"),
            "should reject non-literal argument, got: {err}"
        );
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nexa_globals_{}__{}", name, std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn write_module(dir: &std::path::Path, file: &str, src: &str) -> std::path::PathBuf {
        let p = dir.join(file);
        fs::write(&p, src).unwrap();
        p
    }
    fn build_and_run(entry: &std::path::Path) -> Result<String, String> {
        build_and_run_with_args(entry, &[], &[])
    }
    fn build_and_run_with_args(entry: &std::path::Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String, String> {
        build_and_run_with_environment(entry, args, envs, &[])
    }
    fn build_module_executable(entry: &std::path::Path) -> Result<std::path::PathBuf, String> {
        let flat = crate::modules::resolve_and_flatten(entry)?;
        let (externs, clean) = extract_extern_blocks(&flat.code)?;
        let swc_src = blank_defer_markers(&blank_unsafe_markers(&clean)?)?;
        let filename = entry.file_name().unwrap_or_default().to_string_lossy().to_string();
        let (module, flat_base) = parse_swc_module_with_base(&swc_src, &filename)?;
        checker::set_diagnostic_sources(flat.diagnostic_sources.iter().map(|(filename, source, offset)| {
            (filename.clone(), source.clone(), flat_base.saturating_add(*offset as u32))
        }).collect());
        let inferred_returns = check_module_with_externs(&module, &externs, &flat.namespaces)?;
        let (classes, interfaces, functions, globals) =
            lowering::lower(&module, flat_base, &clean, &externs, &flat.namespaces, &inferred_returns)?;
        let mut functions = monomorphize(functions)?;
        inject_global_init(&mut functions, &globals);
        let mut c = Compiler::new().map_err(|e| e.to_string())?;
        c.register_class_layouts(&classes)?;
        c.register_interface_layouts(&interfaces)?;
        c.declare_externs(&externs)?;
        c.compile(&classes, &functions, &globals)?;
        let unique = entry.parent().unwrap_or(Path::new("/tmp")).join(entry.file_stem().unwrap_or_default());
        let objpath = unique.with_extension("o");
        fs::write(&objpath, c.m.finish().emit().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let out = unique.with_extension("bin");
        let status = Command::new("gcc").args([objpath.to_str().unwrap(), runtime_lib(), "-o", out.to_str().unwrap()]).status().map_err(|e| e.to_string())?;
        if !status.success() { return Err("gcc link failed".into()); }
        Ok(out)
    }
    fn build_and_run_with_environment(entry: &std::path::Path, args: &[&str], envs: &[(&str, &str)], removed: &[&str]) -> Result<String, String> {
        let out = build_module_executable(entry)?;
        let mut command = Command::new(&out);
        command.args(args).envs(envs.iter().copied());
        for key in removed { command.env_remove(key); }
        let output = command.output().map_err(|e| e.to_string())?;
        if !output.status.success() { return Err(format!("program failed: {}", String::from_utf8_lossy(&output.stderr))); }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }
    fn build_error(entry: &std::path::Path) -> Result<(), String> {
        let flat = crate::modules::resolve_and_flatten(entry)?;
        let (externs, clean) = extract_extern_blocks(&flat.code)?;
        let swc_src = blank_defer_markers(&blank_unsafe_markers(&clean)?)?;
        let filename = entry.file_name().unwrap_or_default().to_string_lossy().to_string();
        let (module, flat_base) = parse_swc_module_with_base(&swc_src, &filename)?;
        checker::set_diagnostic_sources(flat.diagnostic_sources.iter().map(|(filename, source, offset)| {
            (filename.clone(), source.clone(), flat_base.saturating_add(*offset as u32))
        }).collect());
        let inferred_returns = check_module_with_externs(&module, &externs, &flat.namespaces)?;
        let (classes, interfaces, functions, globals) =
            lowering::lower(&module, flat_base, &clean, &externs, &flat.namespaces, &inferred_returns)?;
        let mut functions = monomorphize(functions)?;
        inject_global_init(&mut functions, &globals);
        let mut c = Compiler::new().map_err(|e| e.to_string())?;
        c.register_interface_layouts(&interfaces)?;
        c.declare_externs(&externs)?;
        c.compile(&classes, &functions, &globals)?;
        Ok(())
    }

    #[test]
    fn module_global_export_import_acceptance() {
        let dir = scratch_dir("acceptance");
        write_module(&dir, "state.ts", r#"
            export let counter: number = 0;

            export function increment(): number {
              counter = counter + 1;
              return counter;
            }
        "#);
        let entry = write_module(&dir, "main.ts", r#"
            import { counter, increment } from "./state.ts";

            function main(): number {
              std.log(increment());  // 1
              std.log(increment());  // 2
              counter = 0;
              std.log(counter);       // 0
              std.log(increment());   // 1
              return 0;
            }
        "#);
        let out = build_and_run(&entry).expect("acceptance program must compile and run");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["1", "2", "0", "1"],
            "imported global must be shared, readable and writable from the importing file");
    }

    #[test]
    fn module_global_read_write_boolean_string() {
        let dir = scratch_dir("boolstring");
        write_module(&dir, "state.ts", r#"
            export let flag: boolean = false;
            export let label: string = "hi";
        "#);
        let entry = write_module(&dir, "main.ts", r#"
            import { flag, label } from "./state.ts";

            function main(): number {
              flag = true;
              std.log(flag);   // true
              std.log(label);  // hi
              flag = false;
              std.log(flag);   // false
              return 0;
            }
        "#);
        let out = build_and_run(&entry).expect("boolean/string globals must compile and run");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["true", "hi", "false"]);
    }

    #[test]
    fn module_global_cross_file_init_order_is_dependency_first() {
        let dir = scratch_dir("initorder");
        write_module(&dir, "dep.ts", r#"
            export let base: number = 10;
            export let derived: number = base + 5;
        "#);
        let entry = write_module(&dir, "main.ts", r#"
            import { base, derived } from "./dep.ts";

            let own: number = derived + 1;

            function main(): number {
              std.log(base);     // 10
              std.log(derived);  // 15
              std.log(own);      // 16
              return 0;
            }
        "#);
        let out = build_and_run(&entry).expect("cross-file init order must compile and run");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, vec!["10", "15", "16"],
            "an imported file's globals must initialize before the importer's own globals");
    }

    #[test]
    fn global_forward_reference_same_file_is_error() {
        let dir = scratch_dir("fwd");
        let entry = write_module(&dir, "main.ts", r#"
            let b: number = a + 1;
            let a: number = 5;
            function main(): number { return 0; }
        "#);
        let err = build_error(&entry).unwrap_err();
        assert!(err.contains("forward-reference"), "expected forward-reference error, got: {err}");
        assert!(err.contains("declaration order"), "expected order message, got: {err}");
    }

    #[test]
    fn global_cross_file_forward_reference_cycle_is_circular_import() {
        let dir = scratch_dir("circ");
        write_module(&dir, "a.ts", r#"
            import { b } from "./b.ts";
            let a: number = b + 1;
            export { a };
        "#);
        write_module(&dir, "b.ts", r#"
            import { a } from "./a.ts";
            let b: number = a + 1;
            export { b };
        "#);
        let entry = write_module(&dir, "main.ts", r#"
            import { a } from "./a.ts";
            function main(): number {
              std.log(a);
              return 0;
            }
        "#);
        let err = build_error(&entry).unwrap_err();
        assert!(err.contains("circular import"), "cross-file global cycle must be caught by circular-import detection, got: {err}");
        assert!(err.starts_with(&format!("{}/b.ts:2:13: error: ", dir.display())), "cycle should point at the import that closes it, got: {err}");
    }

    #[test]
    fn f64_literals_arithmetic_and_comparison() {
        // f64 values flow through locals, params, returns and binary ops; the
        // int literal participates via implicit int->f64 widening.
        let source = r#"
            function main(): number {
              let a: f64 = 1.5;
              let b: f64 = 2.25;
              std.log(2.06666666);
              std.log(a + b);            // 3.75
              std.log(b - a);            // 0.75
              std.log(a * b);            // 3.375
              std.log(b / a);            // 1.5
              std.log(a + 1);            // 2.5 (int widened)
              std.log(10 - a * 4);       // 4
              std.log(a == 1.5);         // true
              std.log(a < b);            // true
              std.log(a >= 5);           // false
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "f64_arith");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["2.06666666", "3.75", "0.75", "3.375", "1.5", "2.5", "4", "true", "true", "false"]);
    }

    #[test]
    fn f32_arithmetic_and_casts() {
        // std.toF32 demotes literals/values to f32; f32 op f32 stays f32.
        let source = r#"
            function main(): number {
              let a: f32 = std.toF32(1.5);
              let b: f32 = std.toF32(2.0);
              std.log(a + b);            // 3.5
              std.log(a * b);            // 3
              let back: f64 = std.toF64(a);
              std.log(back);             // 1.5 (promoted)
              std.log(std.toInt(a + b)); // 3 (truncation not rounding)
              let d: f64 = a + 3;        // f32 promotes to f64 with int
              std.log(d);                // 4.5
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "f32_arith");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["3.5", "3", "1.5", "3", "4.5"]);
    }

    #[test]
    fn f64_internal_function_roundtrip() {
        // f64 params and returns use the XMM registers end to end.
        let source = r#"
            function scale(x: f64, f: number): f64 {
              return x * std.toF64(f);
            }
            function main(): number {
              std.log(scale(0.5, 3));   // 1.5
              std.log(scale(2.0, 10));  // 20
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "f64_fn");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["1.5", "20"]);
    }

    #[test]
    fn f64_and_f32_arrays_store_and_iterate() {
        let source = r#"
            function main(): number {
              let a: f64[] = new Array<f64>(3);
              a[0] = 1.5;
              a[1] = 2.0;
              a[2] = 2.5;
              let sum: f64 = 0.0;
              for (const x of a) {
                sum = sum + x;
              }
              std.log(sum);              // 6
              let f: f32[] = new Array<f32>(2);
              f[0] = std.toF32(1.25);
              f[1] = std.toF32(0.5);
              std.log(f[0] + f[1]);      // 1.75
              let n: number = f.length;
              std.log(n);                // 2
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "f_arrays");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["6", "1.75", "2"]);
    }

    #[test]
    fn float_class_field_mixed_layout() {
        // Fields keep offset-accurate sizes (f64 8B, f32 4B, number 8B).
        let source = r#"
            class Meter {
              value: f64;
              state: number;
              cons: f32;
              constructor(v: f64) {
                this.value = v;
                this.state = 0;
                this.cons = std.toF32(0.5);
              }
              bump(): f64 {
                this.state = this.state + 1;
                return this.value * std.toF64(this.cons) + this.state;
              }
            }
            function main(): number {
              let m = new Meter(4.0);
              std.log(m.bump());         // 1 + 4*0.5 = 3
              std.log(m.bump());         // 2 + 2 = 4
              m.value = 10.0;
              std.log(m.bump());         // 3 + 5 = 8
              std.log(m.state);
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "f_class");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["3", "4", "8", "3"]);
    }

    #[test]
    fn float_global_initialization_and_read() {
        let dir = scratch_dir("fglob");
        let entry = write_module(&dir, "main.ts", r#"
            let G: f64 = 2.5;
            let H: f64 = G * 2;
            let I: f32 = std.toF32(1.5);
            function main(): number {
              std.log(G);   // 2.5
              std.log(H);   // 5
              std.log(I);   // 1.5
              G = 3.25;
              std.log(G);   // 3.25
              return 0;
            }
            main();
        "#);
        let out = build_and_run(&entry).expect("float globals must compile and run");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["2.5", "5", "1.5", "3.25"]);
    }

    #[test]
    fn extern_xmm_double_and_float_roundtrip() {
        // Scalar f64/f32 extern params/returns travel in XMM registers.
        let source = r#"
            extern "C" {
              function nexa_abi_f64_square(x: f64): f64;
              function nexa_abi_f32_wacky(a: f32, b: i64): f32;
            }

            function main(): i64 {
              let q: f64 = unsafe { nexa_abi_f64_square(1.5) };
              std.log(q);                     // 2.25
              std.log(unsafe { nexa_abi_f64_square(3.0) });  // 9
              let w: f32 = unsafe { nexa_abi_f32_wacky(std.toF32(0.5), 3) };
              std.log(w);                     // 0.5 + 3 = 3.5
              return 0;
            }
            main();
        "#;
        let c_helpers = r#"
            #include <stdint.h>
            double nexa_abi_f64_square(double x) { return x * x; }
            float nexa_abi_f32_wacky(float a, int64_t b) { return a + (float)b; }
        "#;
        let out = build_and_run_prog_with_c(source, c_helpers, "abi_xmm");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["2.25", "9", "3.5"]);
    }

    #[test]
    fn float_int_conversions_are_explicit() {
        let source = r#"
            function main(): number {
              std.log(std.toInt(2.7));     // 2 (truncates)
              std.log(std.toInt(std.toF32(2.7)));  // 2
              std.log(std.toF64(7) / 2.0); // 3.5
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog(source, "f_casts");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["2", "2", "3.5"]);
    }

    #[test]
    fn float_destinations_accept_literals_and_cross_float_values() {
        // An f32/f64 destination takes any float-domain value implicitly:
        // typed-global/local demotion (f64 literal -> f32), and promotion.
        let dir = scratch_dir("fdest");
        let entry = write_module(&dir, "main.ts", r#"
            let float: f32 = 0.5;      // f64 literal demotes to the f32 slot
            function main(): number {
              let a: f32 = 1.5;        // local f32 from a literal
              let b: f64 = a;          // f32 promotes to f64 implicitly
              std.log(a);              // 1.5
              std.log(b);              // 1.5
              std.log(float);          // 0.5
              float = 2.25;            // f64 expression demotes into f32
              std.log(float);          // 2.25
              let pi: f64 = 3.14159;
              let rounded: f32 = pi;   // f64 -> f32 at an annotated f32 target
              std.log(rounded);        // 3.14159
              return 0;
            }
            main();
        "#);
        let out = build_and_run(&entry).expect("float destinations must compile and run");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["1.5", "1.5", "0.5", "2.25", "3.14159"]);
    }

    #[test]
    fn modulo_on_explicit_floats_is_rejected() {
        let source = r#"
            function main(): number {
              let a: f64 = 5.0;
              std.log(a % 2.0);
              return 0;
            }
            main();
        "#;
        let err = parse_typescript(source, "f_mod.ts").unwrap_err();
        assert!(err.contains("not supported on float"), "expected float modulo rejection, got: {err}");
    }

    #[test]
    fn float_struct_by_value_uses_sse_registers() {
        let source = r#"
            extern "C" {
              function nexa_abi_f_struct(p: P): P;
            }
            class P {
              x: f64;
              y: f32;
              constructor(x: f64, y: f32) { this.x = x; this.y = y; }
            }
            function main(): number {
              let p: P = unsafe { nexa_abi_f_struct(new P(2.5, 3.5)) };
              std.log(p.x);
              std.log(p.y);
              return 0;
            }
            main();
        "#;
        let c_helpers = r#"
            #include <stdint.h>
            typedef struct { double x; float y; } P;
            P nexa_abi_f_struct(P p) {
                P r = { p.x + 1.0, p.y + 2.0f };
                return r;
            }
        "#;
        let out = build_and_run_prog_with_c(source, c_helpers, "abi_float");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["3.5", "5.5"],
            "SSE struct lanes must round-trip through the C ABI");
    }

    #[test]
    fn structural_interfaces_accept_matching_class() {
        // A class satisfies an interface structurally: it declares every
        // interface field with the same type, in the same order. No `implements`
        // keyword is required; an interface-typed parameter reads fields through
        // the interface's own (identical) layout.
        let dir = scratch_dir("ifeq");
        let entry = write_module(&dir, "main.ts", r#"
            interface Point {
              x: number;
              y: number;
            }
            class Coord {
              x: number;
              y: number;
              constructor(x: number, y: number) {
                this.x = x;
                this.y = y;
              }
            }
            function printPoint(p: Point): void {
              std.log(p.x);
              std.log(p.y);
            }
            function main(): number {
              let c = new Coord(3, 4);
              printPoint(c);
              return 0;
            }
            main();
        "#);
        let out = build_and_run(&entry).expect("matching class must compile and run");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["3", "4"]);
    }

    #[test]
    fn structural_interfaces_reject_missing_field() {
        // A class missing one of the interface's required fields is rejected by
        // the checker when an interface-typed value is handed a concrete class.
        let source = r#"
            interface Point {
              x: number;
              y: number;
            }
            class OneD {
              x: number;
              constructor(x: number) {
                this.x = x;
              }
            }
            function printPoint(p: Point): void {
              std.log(p.x);
              std.log(p.y);
            }
            function main(): number {
              let o = new OneD(1);
              printPoint(o);
              return 0;
            }
            main();
        "#;
        let err = parse_typescript(source, "ifneg.ts").unwrap_err();
        assert!(err.contains("does not satisfy interface Point"), "expected structural rejection, got: {err}");
    }

    #[test]
    fn structural_interfaces_verify_implements_clause() {
        // `implements` is optional; when written, the clause must name a known
        // interface and the class must satisfy it structurally.
        let source = r#"
            interface Point {
              x: number;
              y: number;
            }
            class Fake implements Point {
              x: number;
              constructor(x: number) {
                this.x = x;
              }
            }
            function main(): number {
              return 0;
            }
            main();
        "#;
        let err = parse_typescript(source, "ifimp.ts").unwrap_err();
        assert!(err.contains("does not satisfy interface Point"), "expected implements verification, got: {err}");
    }

    #[test]
    fn object_literals_match_interface_acceptance() {
        // Inline literal in a call argument and a literal initializing an
        // explicitly-interface-typed let; each site synthesizes its own layout.
        let dir = scratch_dir("objacc");
        let entry = write_module(&dir, "main.ts", r#"
            interface Point {
              x: number;
              y: number;
            }
            function printPoint(p: Point): void {
              std.log(p.x);
              std.log(p.y);
            }
            function main(): number {
              printPoint({ x: 5, y: 6 });

              let p: Point = { x: 7, y: 8 };
              printPoint(p);

              return 0;
            }
            main();
        "#);
        let out = build_and_run(&entry).expect("object literal acceptance must compile and run");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["5", "6", "7", "8"]);
    }

    #[test]
    fn object_literal_missing_interface_field_is_rejected() {
        let source = r#"
            interface Point {
              x: number;
              y: number;
            }
            function printPoint(p: Point): void {}
            function main(): number {
              printPoint({ x: 5 });
              return 0;
            }
            main();
        "#;
        let err = parse_typescript(source, "objmiss.ts").unwrap_err();
        assert!(err.contains("object literal does not match interface Point"), "expected missing-field rejection, got: {err}");
        assert!(err.contains("expected 2 field(s)"), "expected field-count diagnostic, got: {err}");
    }

    #[test]
    fn object_literal_mismatched_field_type_is_rejected() {
        let source = r#"
            interface Point {
              x: number;
              y: number;
            }
            function printPoint(p: Point): void {}
            function main(): number {
              printPoint({ x: "five", y: 6 });
              return 0;
            }
            main();
        "#;
        let err = parse_typescript(source, "objty.ts").unwrap_err();
        assert!(err.contains("object literal does not match interface Point"), "expected type-mismatch rejection, got: {err}");
        assert!(err.contains("field `x` has type String"), "expected field-type diagnostic, got: {err}");
    }

    #[test]
    fn object_literal_requires_named_interface_destination() {
        // Bare anonymous object destinations (let x: {a: number} = ...) and
        // untyped object literals are out of scope for this version.
        let source = r#"
            function main(): number {
              let x: { a: number } = { a: 1 };
              return 0;
            }
            main();
        "#;
        let err = parse_typescript(source, "objanon.ts").unwrap_err();
        assert!(err.contains("Nexa type-level checker supports only scalar keyword types"), "expected anonymous-type rejection, got: {err}");
    }

    #[test]
    fn boolean_pointer_and_class_comparisons_and_short_circuit() {
        let source = r#"
            class Item { value: number; constructor(value: number) { this.value = value; } }
            function boom(): boolean { std.log("BOOM"); return true; }
            function main(): number {
              let t: boolean = true;
              let f: boolean = false;
              std.log(t == f);
              std.log(t != f);
              std.log(t == true);
              std.log(f == false);
              std.log(!t);
              std.log(!f);
              std.log(t && f);
              std.log(t || f);
              std.log(f && boom());
              std.log(t || boom());
              std.log(t && boom());
              std.log(f || boom());
              let p: Pointer = std.toCString("a");
              let q: Pointer = std.toCString("b");
              std.log(p == q);
              std.log(p != q);
              std.log(p == p);
              let a: Item = new Item(1);
              let b: Item = new Item(1);
              std.log(a == a);
              std.log(a != b);
              return 0;
            }
            main();
        "#;
        let out = build_and_run_prog_with_externs(source, "bool_ptr_shortcircuit");
        assert_eq!(
            out,
            "false\ntrue\ntrue\ntrue\nfalse\ntrue\nfalse\ntrue\nfalse\ntrue\nBOOM\ntrue\nBOOM\ntrue\nfalse\ntrue\ntrue\ntrue\ntrue\n"
        );
    }

    #[test]
    fn char_at_and_from_c_string_bounds_are_diagnosed() {
        let cases: &[(&str, &str, &str)] = &[
            ("charat_negative", "std.log(std.charAt(\"hi\", -1));", "string index -1 out of bounds (length 2)"),
            ("charat_past_end", "std.log(std.charAt(\"hi\", 1000000));", "string index 1000000 out of bounds (length 2)"),
            ("charat_at_len", "std.log(std.charAt(\"hi\", 2));", "string index 2 out of bounds (length 2)"),
            ("fromcstring_past_end", "std.log(std.fromCString(std.toCString(\"hi\"), 1000000));", "std.fromCString length 1000000 exceeds string length 2"),
            ("fromcstring_one_past_end", "std.log(std.fromCString(std.toCString(\"hi\"), 3));", "std.fromCString length 3 exceeds string length 2"),
        ];
        for (tag, body, expected_stderr) in cases {
            let source = format!("function main(): number {{\n  {body}\n  return 0;\n}}\nmain();\n");
            let exe = compile_prog_with_externs(&source, &format!("str_bounds_{tag}"));
            let output = Command::new(exe).output().unwrap();
            assert_eq!(output.status.code(), Some(134), "{tag}: unexpected exit status");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(expected_stderr), "{tag}: expected `{expected_stderr}` in stderr, got `{stderr}`");
        }
    }

    #[test]
    fn char_at_and_from_c_string_valid_lengths_work() {
        let source = r#"
            import * as fs from "std/fs";

            function main(): number {
              std.log(std.charAt("hi", 0));
              std.log(std.charAt("hi", 1));
              std.log(std.fromCString(std.toCString("hi"), 2));
              let buf: Buffer = fs.bufferFromString("hello");
              std.log(std.fromCString(buf.data, buf.length));
              fs.freeBuffer(buf);
              return 0;
            }
            main();
        "#;
        let dir = scratch_dir("str_bounds_ok");
        let entry = write_module(&dir, "main.ts", source);
        assert_eq!(build_and_run(&entry).unwrap(), "h\ni\nhi\nhello\n");
    }

    #[test]
    fn mem_alloc_rejects_nonpositive_and_overflowing_sizes() {
        let source = r#"
            import * as mem from "std/mem";

            function main(): number {
              let neg: Pointer = mem.alloc(-16);
              std.log(std.ptrToNum(neg) == 0);
              mem.dealloc(neg);
              let zero: Pointer = mem.alloc(0);
              std.log(std.ptrToNum(zero) == 0);
              mem.dealloc(zero);
              let overflow: Pointer = mem.alloc(9223372036854775807);
              std.log(std.ptrToNum(overflow) == 0);
              mem.dealloc(overflow);
              let ok: Pointer = mem.alloc(16);
              std.log(std.ptrToNum(ok) > 0);
              mem.dealloc(ok);
              return 0;
            }
            main();
        "#;
        let dir = scratch_dir("mem_alloc_bounds");
        let entry = write_module(&dir, "main.ts", source);
        assert_eq!(build_and_run(&entry).unwrap(), "true\ntrue\ntrue\ntrue\n");
    }

    #[test]
    fn cli_args_accept_output_flag_before_source() {
        let args = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_cli_args(&args(&["-o", "/tmp/out", "build", "--debug", "prog.ts"])),
            Ok((true, "prog.ts".to_string(), "/tmp/out".to_string()))
        );
        assert_eq!(
            parse_cli_args(&args(&["prog.ts", "-o", "/tmp/out"])),
            Ok((false, "prog.ts".to_string(), "/tmp/out".to_string()))
        );
        assert_eq!(
            parse_cli_args(&args(&["prog.ts"])),
            Ok((false, "prog.ts".to_string(), "a.out".to_string()))
        );
        assert!(parse_cli_args(&args(&["-o"])).is_err());
    }
}

#[cfg(test)]
fn compile_with_externs(source: &str, externs: &HashMap<String, ExternSig>) -> Result<(), String> {
    let (classes, interfaces, functions, _globals) = parse_nexa_with_externs(source, externs)?;
    let mut c = Compiler::new().map_err(|e| e.to_string())?;
    c.register_class_layouts(&classes)?;
    c.register_interface_layouts(&interfaces)?;
    c.declare_externs(externs)?;
    c.compile(&classes, &functions, &[])?;
    Ok(())
}
