//! Lower the checked SWC module to the native compiler's existing HIR.
//! Nexa's unsafe/defer markers are blanked before SWC parsing; their original
//! byte offsets are retained so we can restore those constructs here.

use crate::{
    checker,
    ir::{self, IrType},
    ClassDecl, Expr, ExternSig, Fun, GlobalDecl, InterfaceDecl, Stmt,
};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};
use swc_common::{Span, Spanned};
use swc_ecma_ast as swc;

pub(crate) fn lower(
    module: &swc::Module,
    base: u32,
    source: &str,
    externs: &HashMap<String, ExternSig>,
    namespaces: &HashMap<String, HashSet<String>>,
    inferred: &HashMap<String, ir::Ty>,
) -> Result<
    (
        Vec<ClassDecl>,
        Vec<InterfaceDecl>,
        Vec<Fun>,
        Vec<GlobalDecl>,
    ),
    String,
> {
    let mut unsafe_ranges = Vec::new();
    let mut pos = 0;
    while let Some(start) = crate::find_word_from(source, "unsafe", pos) {
        let open = start + "unsafe".len() + source[start + "unsafe".len()..].len()
            - source[start + "unsafe".len()..].trim_start().len();
        if source.as_bytes().get(open) == Some(&b'{') {
            let close = crate::match_brace(source, open)?;
            unsafe_ranges.push(open + 1..close);
            pos = open + 1;
        } else {
            pos = start + "unsafe".len();
        }
    }
    let mut l = Lowerer {
        base,
        source,
        externs,
        namespaces,
        unsafe_ranges,
        active_unsafe: Vec::new(),
        object_index: 0,
        type_param: None,
    };
    let mut classes = Vec::new();
    let mut interfaces = Vec::new();
    let mut functions = Vec::new();
    let mut globals = Vec::new();
    for item in &module.body {
        match item {
            swc::ModuleItem::Stmt(swc::Stmt::Decl(decl)) => match decl {
                swc::Decl::Fn(f) => {
                    let mut fun = l.function(f.ident.sym.to_string(), &f.function, None)?;
                    if let Some(ty) = inferred.get(&fun.name) {
                        fun.return_type = ir::ty_to_ir(*ty);
                    }
                    functions.push(fun);
                }
                swc::Decl::Class(c) => classes.push(l.class(c)?),
                swc::Decl::TsInterface(i) => {
                    let mut fields = Vec::new();
                    for member in &i.body.body {
                        let swc::TsTypeElement::TsPropertySignature(p) = member else {
                            return Err("unsupported interface member in lowering".into());
                        };
                        let swc::Expr::Ident(name) = &*p.key else {
                            return Err("interface field must be an identifier".into());
                        };
                        fields.push((
                            name.sym.to_string(),
                            l.annotation(p.type_ann.as_deref())?
                                .ok_or("missing interface field type")?,
                        ));
                    }
                    interfaces.push(InterfaceDecl {
                        name: i.id.sym.to_string(),
                        fields,
                    });
                }
                swc::Decl::Var(v) => {
                    let (name, ty, init) = l.variable(v)?;
                    globals.push(GlobalDecl {
                        name,
                        ty: ty.ok_or("missing global type")?,
                        init,
                    });
                }
                _ => return Err("unsupported top-level declaration in lowering".into()),
            },
            // The checker permits the optional entry-point invocation only.
            swc::ModuleItem::Stmt(swc::Stmt::Expr(e))
                if matches!(&*e.expr,
                swc::Expr::Call(c) if c.args.is_empty() && matches!(&c.callee, swc::Callee::Expr(x)
                    if matches!(&**x, swc::Expr::Ident(i) if i.sym == "main"))) => {}
            swc::ModuleItem::Stmt(swc::Stmt::Empty(_)) => {}
            _ => {
                return Err(l.error(
                    item.span(),
                    "executable statements must be inside a function",
                ))
            }
        }
    }
    Ok((classes, interfaces, functions, globals))
}

struct Lowerer<'a> {
    base: u32,
    source: &'a str,
    externs: &'a HashMap<String, ExternSig>,
    namespaces: &'a HashMap<String, HashSet<String>>,
    unsafe_ranges: Vec<Range<usize>>,
    active_unsafe: Vec<usize>,
    object_index: usize,
    type_param: Option<String>,
}

impl Lowerer<'_> {
    fn offset(&self, span: Span) -> usize {
        span.lo.0.saturating_sub(self.base) as usize
    }
    fn error(&self, span: Span, message: impl Into<String>) -> String {
        checker::diagnostic_at(span, message.into())
    }
    fn annotation(&self, ann: Option<&swc::TsTypeAnn>) -> Result<Option<IrType>, String> {
        let Some(ann) = ann else {
            return Ok(None);
        };
        if let swc::TsType::TsTypeRef(r) = &*ann.type_ann {
            if let swc::TsEntityName::Ident(i) = &r.type_name {
                if self.type_param.as_deref() == Some(i.sym.as_ref()) {
                    return Ok(Some(IrType::TParam));
                }
            }
        }
        checker::ts_type(&ann.type_ann).map(|t| t.map(ir::ty_to_ir))
    }
    fn variable(&mut self, v: &swc::VarDecl) -> Result<(String, Option<IrType>, Expr), String> {
        if v.decls.len() != 1 {
            return Err("Nexa requires one variable per declaration".into());
        }
        let d = &v.decls[0];
        let swc::Pat::Ident(i) = &d.name else {
            return Err(self.error(d.span, "variable must be an identifier"));
        };
        let init = d
            .init
            .as_deref()
            .ok_or_else(|| self.error(d.span, "variable requires an initializer"))?;
        Ok((
            i.id.sym.to_string(),
            self.annotation(i.type_ann.as_deref())?,
            self.expr(init)?,
        ))
    }
    fn function(
        &mut self,
        name: String,
        f: &swc::Function,
        this: Option<&str>,
    ) -> Result<Fun, String> {
        if f.is_async || f.is_generator || f.this_param.is_some() || !f.decorators.is_empty() {
            return Err(self.error(
                f.span,
                "async, generator, decorated, and explicit-this functions are unsupported",
            ));
        }
        let old = self.type_param.take();
        self.type_param = f
            .type_params
            .as_deref()
            .and_then(|p| p.params.first())
            .map(|p| p.name.sym.to_string());
        let type_param = self.type_param.clone();
        let mut params = Vec::new();
        let mut param_types = Vec::new();
        if let Some(class) = this {
            params.push("this".into());
            param_types.push(IrType::Class(crate::leak_str(class)));
        }
        for p in &f.params {
            let swc::Pat::Ident(i) = &p.pat else {
                return Err(self.error(p.span, "parameter must be an identifier"));
            };
            params.push(i.id.sym.to_string());
            param_types.push(
                self.annotation(i.type_ann.as_deref())?
                    .ok_or("missing parameter type")?,
            );
        }
        let return_type = self
            .annotation(f.return_type.as_deref())?
            .unwrap_or(IrType::Any);
        let body = self.function_body(f.body.as_ref().ok_or("function requires a body")?)?;
        self.type_param = old;
        Ok(Fun {
            name,
            params,
            param_types,
            return_type,
            body,
            type_param,
        })
    }
    fn class(&mut self, c: &swc::ClassDecl) -> Result<ClassDecl, String> {
        if c.class.super_class.is_some()
            || c.class.type_params.is_some()
            || !c.class.decorators.is_empty()
            || c.class.is_abstract
        {
            return Err(self.error(
                c.class.span,
                "class inheritance, generics, decorators, and abstract classes are unsupported",
            ));
        }
        let name = c.ident.sym.to_string();
        let mut fields = Vec::new();
        let mut methods = Vec::new();
        let mut constructor = None;
        for member in &c.class.body {
            match member {
                swc::ClassMember::ClassProp(p) => {
                    if p.is_static
                        || p.value.is_some()
                        || p.is_optional
                        || p.is_abstract
                        || !p.decorators.is_empty()
                    {
                        return Err(self.error(p.span, "static, initialized, optional, abstract, or decorated fields are unsupported"));
                    }
                    let swc::PropName::Ident(i) = &p.key else {
                        return Err(self.error(p.span, "field must be an identifier"));
                    };
                    fields.push((
                        i.sym.to_string(),
                        self.annotation(p.type_ann.as_deref())?
                            .ok_or("missing field type")?,
                    ));
                }
                swc::ClassMember::Method(m) => {
                    if m.is_static
                        || m.is_abstract
                        || m.is_optional
                        || m.kind != swc::MethodKind::Method
                    {
                        return Err(self.error(m.span, "static methods, accessors, and abstract or optional methods are unsupported"));
                    }
                    let swc::PropName::Ident(i) = &m.key else {
                        return Err(self.error(m.span, "method must be an identifier"));
                    };
                    methods.push(self.function(
                        format!("{name}.{}", i.sym),
                        &m.function,
                        Some(&name),
                    )?);
                }
                swc::ClassMember::Constructor(c) => {
                    let mut params = vec!["this".into()];
                    let mut param_types = vec![IrType::Class(crate::leak_str(&name))];
                    for p in &c.params {
                        let swc::ParamOrTsParamProp::Param(p) = p else {
                            return Err(self.error(c.span, "unsupported constructor parameter"));
                        };
                        let swc::Pat::Ident(i) = &p.pat else {
                            return Err(self.error(p.span, "parameter must be an identifier"));
                        };
                        params.push(i.id.sym.to_string());
                        param_types.push(
                            self.annotation(i.type_ann.as_deref())?
                                .ok_or("missing parameter type")?,
                        );
                    }
                    let body = match &c.body {
                        Some(b) => self.function_body(b)?,
                        None => Vec::new(),
                    };
                    constructor = Some(Fun {
                        name: format!("{name}__constructor"),
                        params,
                        param_types,
                        return_type: IrType::Void,
                        body,
                        type_param: None,
                    });
                }
                swc::ClassMember::Empty(_) => {}
                _ => return Err("unsupported class member in lowering".into()),
            }
        }
        let constructor = constructor.unwrap_or_else(|| Fun {
            name: format!("{name}__constructor"),
            params: vec!["this".into()],
            param_types: vec![IrType::Class(crate::leak_str(&name))],
            return_type: IrType::Void,
            body: vec![],
            type_param: None,
        });
        Ok(ClassDecl {
            name,
            fields,
            constructor,
            methods,
        })
    }
    fn block(&mut self, b: &swc::BlockStmt) -> Result<Vec<Stmt>, String> {
        self.statements(&b.stmts)
    }
    fn function_body(&mut self, b: &swc::FunctionBody) -> Result<Vec<Stmt>, String> {
        self.statements(&b.stmts)
    }
    fn statements(&mut self, stmts: &[swc::Stmt]) -> Result<Vec<Stmt>, String> {
        let mut result = Vec::new();
        let mut i = 0;
        while i < stmts.len() {
            let offset = self.offset(stmts[i].span());
            // Unsafe statement blocks lose their braces in the SWC input.
            // Reconstruct their scope; expression-form unsafe starts inside
            // a statement, so its statement span is outside the range.
            let range = self
                .unsafe_ranges
                .iter()
                .enumerate()
                .filter(|(n, r)| !self.active_unsafe.contains(n) && r.contains(&offset))
                .max_by_key(|(_, r)| r.end - r.start)
                .map(|(n, r)| (n, r.clone()));
            if let Some((n, range)) = range {
                let start = i;
                while i < stmts.len() && range.contains(&self.offset(stmts[i].span())) {
                    i += 1;
                }
                self.active_unsafe.push(n);
                let body = self.statements(&stmts[start..i]);
                self.active_unsafe.pop();
                result.push(Stmt::Block(body?));
            } else {
                result.push(self.stmt(&stmts[i])?);
                i += 1;
            }
        }
        Ok(result)
    }
    fn body(&mut self, s: &swc::Stmt) -> Result<Vec<Stmt>, String> {
        if let swc::Stmt::Block(b) = s {
            self.block(b)
        } else {
            Ok(vec![self.stmt(s)?])
        }
    }
    fn assignment(&mut self, a: &swc::AssignExpr) -> Result<Stmt, String> {
        if a.op != swc::AssignOp::Assign {
            return Err(self.error(a.span, "compound assignment is not supported"));
        }
        let value = self.expr(&a.right)?;
        match &a.left {
            swc::AssignTarget::Simple(swc::SimpleAssignTarget::Ident(i)) => {
                Ok(Stmt::Assign(i.id.sym.to_string(), value))
            }
            swc::AssignTarget::Simple(swc::SimpleAssignTarget::Member(m)) => match &m.prop {
                swc::MemberProp::Ident(i) => Ok(Stmt::FieldAssign(
                    Box::new(self.expr(&m.obj)?),
                    i.sym.to_string(),
                    value,
                )),
                swc::MemberProp::Computed(c) => Ok(Stmt::IndexAssign(
                    self.expr(&m.obj)?,
                    self.expr(&c.expr)?,
                    value,
                )),
                _ => Err(self.error(m.span, "unsupported assignment target")),
            },
            _ => Err(self.error(a.span, "unsupported assignment target")),
        }
    }
    fn expr_stmt(&mut self, e: &swc::Expr) -> Result<Stmt, String> {
        if let swc::Expr::Assign(a) = e {
            self.assignment(a)
        } else {
            Ok(Stmt::Expr(self.expr(e)?))
        }
    }
    fn stmt(&mut self, s: &swc::Stmt) -> Result<Stmt, String> {
        Ok(match s {
            swc::Stmt::Decl(swc::Decl::Var(v)) => {
                let (n, t, e) = self.variable(v)?;
                Stmt::Let(n, t, e)
            }
            swc::Stmt::Return(r) => Stmt::Return(match &r.arg {
                Some(e) => self.expr(e)?,
                None => Expr::Num(0),
            }),
            swc::Stmt::Expr(e) => self.expr_stmt(&e.expr)?,
            swc::Stmt::Block(b) => {
                let off = self.offset(b.span);
                let prefix = self.source.get(..off).unwrap_or("").trim_end();
                let is_defer = prefix.strip_suffix("defer").is_some_and(|p| {
                    p.chars()
                        .last()
                        .is_none_or(|c| !c.is_alphanumeric() && c != '_')
                });
                let body = self.block(b)?;
                if is_defer {
                    Stmt::Defer(body)
                } else {
                    Stmt::Block(body)
                }
            }
            swc::Stmt::If(i) => Stmt::If(
                self.expr(&i.test)?,
                self.body(&i.cons)?,
                match &i.alt {
                    Some(s) => self.body(s)?,
                    None => vec![],
                },
            ),
            swc::Stmt::While(w) => Stmt::While(self.expr(&w.test)?, self.body(&w.body)?),
            swc::Stmt::For(f) => {
                let init = match &f.init {
                    Some(swc::VarDeclOrExpr::VarDecl(v)) => {
                        let (n, t, e) = self.variable(v)?;
                        Stmt::Let(n, t, e)
                    }
                    Some(swc::VarDeclOrExpr::Expr(e)) => self.expr_stmt(e)?,
                    None => Stmt::Block(vec![]),
                };
                let test = match &f.test {
                    Some(e) => self.expr(e)?,
                    None => Expr::Bool(true),
                };
                let update = match &f.update {
                    Some(e) => self.expr_stmt(e)?,
                    None => Stmt::Block(vec![]),
                };
                Stmt::For(Box::new(init), test, Box::new(update), self.body(&f.body)?)
            }
            swc::Stmt::ForOf(f) => {
                let swc::ForHead::VarDecl(v) = &f.left else {
                    return Err(self.error(f.span, "for...of requires a const binder"));
                };
                let [d] = v.decls.as_slice() else {
                    return Err(self.error(f.span, "for...of requires one binder"));
                };
                let swc::Pat::Ident(i) = &d.name else {
                    return Err(self.error(f.span, "for...of requires an identifier"));
                };
                Stmt::ForOf(
                    self.expr(&f.right)?,
                    i.id.sym.to_string(),
                    self.body(&f.body)?,
                )
            }
            swc::Stmt::Empty(_) => Stmt::Block(vec![]),
            _ => return Err(self.error(s.span(), "unsupported statement in lowering")),
        })
    }
    fn args(&mut self, args: &[swc::ExprOrSpread]) -> Result<Vec<Expr>, String> {
        args.iter()
            .map(|a| {
                if a.spread.is_some() {
                    return Err(self.error(a.span(), "spread is not supported"));
                }
                self.expr(&a.expr)
            })
            .collect()
    }
    fn named(&self, e: &swc::Expr) -> Option<String> {
        match e {
            swc::Expr::Ident(i) => Some(i.sym.to_string()),
            swc::Expr::Member(m) => {
                if let swc::Expr::Member(parent) = &*m.obj {
                    if let (
                        swc::Expr::Ident(root),
                        swc::MemberProp::Ident(group),
                        swc::MemberProp::Ident(member),
                    ) = (&*parent.obj, &parent.prop, &m.prop)
                    {
                        if root.sym == "std" && group.sym == "process" {
                            return Some(format!("std.process.{}", member.sym));
                        }
                    }
                }
                let swc::Expr::Ident(root) = &*m.obj else {
                    return None;
                };
                let swc::MemberProp::Ident(prop) = &m.prop else {
                    return None;
                };
                if self
                    .namespaces
                    .get(root.sym.as_ref())
                    .is_some_and(|s| s.contains(prop.sym.as_ref()))
                {
                    Some(prop.sym.to_string())
                } else if root.sym == "std" || root.sym == "console" {
                    Some(format!("{}.{}", root.sym, prop.sym))
                } else {
                    None
                }
            }
            _ => None,
        }
    }
    fn expr(&mut self, e: &swc::Expr) -> Result<Expr, String> {
        Ok(match e {
            swc::Expr::Ident(i) => Expr::Var(i.sym.to_string()),
            swc::Expr::This(_) => Expr::Var("this".into()),
            swc::Expr::Lit(swc::Lit::Bool(b)) => Expr::Bool(b.value),
            swc::Expr::Lit(swc::Lit::Str(s)) => {
                Expr::Str(s.value.to_string_lossy().as_bytes().to_vec())
            }
            swc::Expr::Lit(swc::Lit::Num(n)) => {
                let raw = n.raw.as_deref().unwrap_or("");
                if !raw.contains(['.', 'e', 'E']) {
                    if let Ok(n) = raw.parse::<i64>() {
                        Expr::Num(n)
                    } else if let Ok(n) = raw.parse::<u64>() {
                        Expr::UNum(n)
                    } else {
                        Expr::FNum(n.value)
                    }
                } else {
                    Expr::FNum(n.value)
                }
            }
            swc::Expr::Paren(p) => self.expr(&p.expr)?,
            swc::Expr::TsAs(a) => self.expr(&a.expr)?,
            swc::Expr::TsNonNull(n) => self.expr(&n.expr)?,
            swc::Expr::Unary(u) => {
                let op = match u.op {
                    swc::UnaryOp::Bang => '!',
                    swc::UnaryOp::Minus => '-',
                    swc::UnaryOp::Plus => return self.expr(&u.arg),
                    _ => return Err(self.error(u.span, "unsupported unary operator")),
                };
                Expr::Unary(op, Box::new(self.expr(&u.arg)?))
            }
            swc::Expr::Bin(b) => {
                use swc::BinaryOp::*;
                let op = match b.op {
                    Add => "+",
                    Sub => "-",
                    Mul => "*",
                    Div => "/",
                    Mod => "%",
                    EqEq | EqEqEq => "==",
                    NotEq | NotEqEq => "!=",
                    Lt => "<",
                    LtEq => "<=",
                    Gt => ">",
                    GtEq => ">=",
                    LogicalAnd => "&&",
                    LogicalOr => "||",
                    _ => return Err(self.error(b.span, "unsupported binary operator")),
                };
                Expr::Bin(
                    Box::new(self.expr(&b.left)?),
                    op.into(),
                    Box::new(self.expr(&b.right)?),
                )
            }
            swc::Expr::Array(a) => {
                let mut values = Vec::new();
                for el in &a.elems {
                    let el = el
                        .as_ref()
                        .ok_or_else(|| self.error(a.span, "array holes are unsupported"))?;
                    if el.spread.is_some() {
                        return Err(self.error(a.span, "array spread is unsupported"));
                    }
                    values.push(self.expr(&el.expr)?);
                }
                Expr::Array(values)
            }
            swc::Expr::Object(o) => {
                let name = format!("__objlit_{}", self.object_index);
                self.object_index += 1;
                let mut fields = Vec::new();
                for p in &o.props {
                    let swc::PropOrSpread::Prop(p) = p else {
                        return Err(self.error(o.span, "unsupported object spread"));
                    };
                    let swc::Prop::KeyValue(kv) = &**p else {
                        return Err(self.error(o.span, "unsupported object property"));
                    };
                    let swc::PropName::Ident(i) = &kv.key else {
                        return Err(self.error(o.span, "object key must be an identifier"));
                    };
                    fields.push((i.sym.to_string(), self.expr(&kv.value)?));
                }
                Expr::ObjectLiteral(name, fields)
            }
            swc::Expr::Member(m) => {
                if let Some(n) = self.named(e) {
                    Expr::Var(n)
                } else {
                    match &m.prop {
                        swc::MemberProp::Ident(i) => {
                            Expr::FieldAccess(Box::new(self.expr(&m.obj)?), i.sym.to_string())
                        }
                        swc::MemberProp::Computed(c) => {
                            Expr::Index(Box::new(self.expr(&m.obj)?), Box::new(self.expr(&c.expr)?))
                        }
                        _ => return Err(self.error(m.span, "unsupported member access")),
                    }
                }
            }
            swc::Expr::Call(c) => {
                let swc::Callee::Expr(callee) = &c.callee else {
                    return Err(self.error(c.span, "unsupported call"));
                };
                let args = self.args(&c.args)?;
                if let Some(mut name) = self.named(callee) {
                    if name == "console.log" {
                        name = "std.log".into();
                    }
                    if self.externs.contains_key(&name)
                        && !self
                            .unsafe_ranges
                            .iter()
                            .any(|r| r.contains(&self.offset(c.span)))
                    {
                        return Err(self.error(c.span, format!("call to extern function `{name}` must be made inside an unsafe block")));
                    }
                    if let Some(types) = &c.type_args {
                        let [ty] = types.params.as_slice() else {
                            return Err(self.error(c.span, "expected one type argument"));
                        };
                        let ty = self
                            .annotation(Some(&swc::TsTypeAnn {
                                span: ty.span(),
                                type_ann: ty.clone(),
                            }))?
                            .ok_or("missing type argument")?;
                        Expr::CallGeneric(name, ty, args)
                    } else {
                        Expr::Call(name, args)
                    }
                } else if let swc::Expr::Member(m) = &**callee {
                    let swc::MemberProp::Ident(i) = &m.prop else {
                        return Err(self.error(m.span, "unsupported method call"));
                    };
                    Expr::MethodCall(Box::new(self.expr(&m.obj)?), i.sym.to_string(), args)
                } else {
                    if !args.is_empty() {
                        return Err(self.error(c.span, "closure calls take no arguments"));
                    }
                    Expr::CallClosure(Box::new(self.expr(callee)?))
                }
            }
            swc::Expr::New(n) => {
                let mut name = self
                    .named(&n.callee)
                    .ok_or_else(|| self.error(n.span, "unsupported constructor"))?;
                if name == "Array" && n.type_args.as_deref().and_then(|a| a.params.first())
                    .is_some_and(|t| matches!(&**t, swc::TsType::TsKeywordType(k) if k.kind == swc::TsKeywordTypeKind::TsStringKeyword)) {
                    name = "Array<string>".into();
                }
                Expr::New(name, self.args(n.args.as_deref().unwrap_or(&[]))?)
            }
            swc::Expr::Arrow(a) => {
                if a.is_async || a.is_generator || !a.params.is_empty() || a.type_params.is_some() {
                    return Err(self.error(
                        a.span,
                        "only synchronous, non-generic, zero-argument closures are supported",
                    ));
                }
                let swc::ArrowFunctionBody::FunctionBody(b) = &*a.body else {
                    return Err(self.error(a.span, "closure requires a block body"));
                };
                Expr::Closure(self.function_body(b)?)
            }
            _ => return Err(self.error(e.span(), "unsupported expression in lowering")),
        })
    }
}
