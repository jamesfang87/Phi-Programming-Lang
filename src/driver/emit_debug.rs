use std::collections::HashMap;

use crate::ast::interner::Resolved;
use crate::ast::visit::{self, Visitor as AstVisitor};
use crate::ast::{
    Ast, Expr as AstExpr, Function as AstFunction, Generic as AstGeneric, Ident as AstIdent,
    ImplBlock as AstImplBlock, Item as AstItem, ItemKind as AstItemKind, Module,
    NodeId as AstNodeId, Param as AstParam, Pat as AstPat, PatKind as AstPatKind, Path as AstPath,
    SelfParam as AstSelfParam, Symbol, Ty as AstTy,
};
use crate::driver::source::{FileOrigin, SrcSpan};
use crate::hir::{DefId, Hir, HirId, Node, OwnerNode};
use crate::mir::{Body, Instance};
use crate::nameres::results::NameResolutions;
use crate::nameres::{
    LocalRes as NameResLocal, Res as NameResRes, TyDefRes as TyDef, TypeRes as NameResType,
};
use crate::session::Session;
use crate::typeck::results::TypeResolutions;
use crate::typeck::ty::ctx::TyCtx;
use crate::typeck::ty::{Ty, TyKind};

fn is_user_def(session: &Session, hir: &Hir, def_id: DefId) -> bool {
    is_user_span(session, hir.def(def_id).span())
}

fn def_name(session: &Session, hir: &Hir, def_id: DefId) -> Resolved {
    match hir.def(def_id) {
        OwnerNode::Module(m) => m
            .path
            .segments
            .last()
            .map(|seg| session.resolve(seg.text))
            .unwrap_or_else(|| Resolved::from("<root>")),
        OwnerNode::Function(f) => session.resolve(f.name.text),
        OwnerNode::Struct(s) => session.resolve(s.name.text),
        OwnerNode::Enum(e) => session.resolve(e.name.text),
        OwnerNode::Trait(t) => session.resolve(t.name.text),
        OwnerNode::ImplBlock(_) => Resolved::from("<impl>"),
        OwnerNode::Closure(_) => Resolved::from("<closure>"),
    }
}

fn fmt_def(session: &Session, hir: &Hir, def_id: DefId) -> String {
    let hir_id = def_id.owner_id();
    format!("{} ({hir_id:?})", def_name(session, hir, def_id))
}

fn node_kind(node: &Node) -> String {
    fn variant_name<T: std::fmt::Debug>(value: &T) -> String {
        let debug = format!("{value:?}");
        let end = debug
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(debug.len());
        debug[..end].to_string()
    }

    match node {
        Node::Owner(owner) => format!("Owner::{}", variant_name(owner)),
        Node::Stmt(stmt) => format!("Stmt::{}", variant_name(&stmt.kind)),
        Node::Expr(expr) => format!("Expr::{}", variant_name(&expr.kind)),
        Node::Pat(pat) => format!("Pat::{}", variant_name(&pat.kind)),
        Node::Ty(ty) => format!("Ty::{}", variant_name(&ty.kind)),
        other => other.kind_name().to_string(),
    }
}

/// The longest a source snippet in a summary is allowed to be before it's cut off with `...`,
const MAX_SNIPPET_LEN: usize = 60;

/// Collapses `text` to a single line (removing newlines and indentation from multi-line spans)
/// and truncates it to [`MAX_SNIPPET_LEN`].
fn snippet(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > MAX_SNIPPET_LEN {
        format!(
            "{}...",
            one_line.chars().take(MAX_SNIPPET_LEN).collect::<String>()
        )
    } else {
        one_line
    }
}

fn fmt_node_summary(session: &Session, hir: &Hir, hir_id: HirId) -> String {
    let node = hir.node(hir_id);
    let kind = node_kind(node);
    let span = node.span();

    let Some(file) = session.file_containing(span.begin()) else {
        return kind;
    };
    let (line, col) = file.line_col(span.begin());
    let location = format!("{}:{line}:{col}", file.name);

    match session.text_of(span) {
        Some(text) => format!("{kind} `{}` ({location})", snippet(&text)),
        None => format!("{kind} ({location})"),
    }
}

/// One indent level, in spaces.
const INDENT: &str = "    ";

fn pad(indent: usize) -> String {
    INDENT.repeat(indent)
}

fn format_block(open: &str, close: &str, items: &[String], indent: usize) -> String {
    if items.is_empty() {
        return format!("{open}{close}");
    }

    let inner = pad(indent + 1);
    let body: String = items
        .iter()
        .map(|item| format!("{inner}{item},\n"))
        .collect();
    format!("{open}\n{body}{}{close}", pad(indent))
}

fn fmt_ty(session: &Session, hir: &Hir, tcx: &TyCtx, ty: Ty, indent: usize) -> String {
    match tcx.kind(ty) {
        TyKind::Var(var) => format!("{var:?}"),
        TyKind::Primitive(prim) => format!("{prim:?}"),
        TyKind::Adt { def, args } => {
            let name = fmt_def(session, hir, *def);
            if args.is_empty() {
                return name;
            }
            let args: Vec<_> = args
                .iter()
                .map(|a| fmt_ty(session, hir, tcx, *a, indent + 1))
                .collect();
            format!("{name}{}", format_block("<", ">", &args, indent))
        }
        TyKind::Generic(id) => format!("Generic({id:?})"),
        TyKind::SelfTy(def) => format!("SelfTy({})", fmt_def(session, hir, *def)),
        TyKind::Ref { base, mutability } => {
            let inner = pad(indent + 1);
            format!(
                "Ref {{\n{inner}base: {},\n{inner}mutability: {mutability:?},\n{}}}",
                fmt_ty(session, hir, tcx, *base, indent + 1),
                pad(indent)
            )
        }
        TyKind::Any(base) => format!("Any({})", fmt_ty(session, hir, tcx, *base, indent)),
        TyKind::Iso(base) => format!("Iso({})", fmt_ty(session, hir, tcx, *base, indent)),
        TyKind::Tuple(elems) => {
            let elems: Vec<_> = elems
                .iter()
                .map(|e| fmt_ty(session, hir, tcx, *e, indent + 1))
                .collect();
            format_block("(", ")", &elems, indent)
        }
        TyKind::Array { elem, len } => {
            let inner = pad(indent + 1);
            format!(
                "Array {{\n{inner}elem: {},\n{inner}len: {len:?},\n{}}}",
                fmt_ty(session, hir, tcx, *elem, indent + 1),
                pad(indent)
            )
        }
        TyKind::Fun { params, ret } => {
            let params: Vec<_> = params
                .iter()
                .map(|p| fmt_ty(session, hir, tcx, *p, indent + 1))
                .collect();
            let ret = ret
                .map(|r| fmt_ty(session, hir, tcx, r, indent))
                .unwrap_or_else(|| "()".to_string());
            format!("{} -> {ret}", format_block("fun(", ")", &params, indent))
        }
        TyKind::Dyn { trait_, args } => {
            let name = format!("dyn {}", fmt_def(session, hir, *trait_));
            if args.is_empty() {
                return name;
            }
            let args: Vec<_> = args
                .iter()
                .map(|a| fmt_ty(session, hir, tcx, *a, indent + 1))
                .collect();
            format!("{name}{}", format_block("<", ">", &args, indent))
        }
        TyKind::Never => "Never".to_string(),
        TyKind::Unit => "Unit".to_string(),
        TyKind::Error => "Error".to_string(),
    }
}

fn is_user_span(session: &Session, span: SrcSpan) -> bool {
    matches!(
        session
            .file_containing(span.begin())
            .map(|file| file.origin),
        Some(FileOrigin::User)
    )
}

pub fn print_ast(session: &Session, ast: &Ast) {
    for mod_id in ast.mod_ids() {
        let module = ast.module(mod_id);
        let imports: Vec<_> = module
            .imports
            .iter()
            .filter(|import| is_user_span(session, import.span))
            .collect();
        let items: Vec<_> = module
            .items
            .iter()
            .filter(|item| is_user_span(session, item.span))
            .collect();
        if imports.is_empty() && items.is_empty() {
            continue;
        }

        println!("// module {}", fmt_mod_path(session, module));
        for import in imports {
            println!("{import:#?}");
        }
        for item in items {
            println!("{item:#?}");
        }
    }
}

fn fmt_mod_path(session: &Session, module: &Module) -> String {
    if module.path.segments.is_empty() {
        return "<root>".to_string();
    }
    module
        .path
        .segments
        .iter()
        .map(|seg| session.resolve(seg.text))
        .collect::<Vec<_>>()
        .join("::")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EmitFilter {
    All,
    UserOnly,
}

impl EmitFilter {
    pub fn includes_core(self) -> bool {
        self == EmitFilter::All
    }
}

pub fn print_hir(session: &Session, hir: &Hir, filter: EmitFilter) {
    if filter.includes_core() {
        println!("{hir:#?}");
        return;
    }

    for def_id in hir.def_ids() {
        if !is_user_def(session, hir, def_id) {
            continue;
        }
        println!("--- {} ---", fmt_def(session, hir, def_id));
        println!("{:#?}", hir.arena(def_id));
    }
}

pub fn print_typeck(
    session: &Session,
    hir: &Hir,
    tcx: &TyCtx,
    results: &TypeResolutions,
    filter: EmitFilter,
) {
    let keep = |def_id: DefId| filter.includes_core() || is_user_def(session, hir, def_id);

    println!("=== TypeCk results ===");
    for (hir_id, ty) in results.tys_iter().filter(|(id, _)| keep(id.owner)) {
        println!(
            "{hir_id:?} :: {} ->\n{}{}",
            fmt_node_summary(session, hir, hir_id),
            pad(1),
            fmt_ty(session, hir, tcx, ty, 1)
        );
    }
}

pub fn print_mir(
    session: &Session,
    hir: &Hir,
    tcx: &TyCtx,
    instances: &HashMap<Instance, Body>,
    filter: EmitFilter,
) {
    println!("=== MIR ===");

    let mut sections: Vec<(String, &Instance, &Body)> = instances
        .iter()
        .filter(|(instance, _)| filter.includes_core() || is_user_def(session, hir, instance.def))
        .map(|(instance, body)| {
            (
                crate::codegen::mangle::mangle(hir, session, tcx, instance),
                instance,
                body,
            )
        })
        .collect();
    sections.sort_by(|(a, ..), (b, ..)| a.cmp(b));

    for (name, instance, body) in sections {
        println!("--- {name} ---");
        println!(
            "def_id: {:?}, any_mode: {:?}, args: {}, arg_count: {}",
            instance.def,
            instance.any_mode,
            instance
                .args
                .iter()
                .map(|&arg| fmt_ty(session, hir, tcx, arg, 0))
                .collect::<Vec<_>>()
                .join(", "),
            body.param_count
        );
        for (index, decl) in body.local_decls.iter().enumerate() {
            let name = decl
                .name
                .map(|ident| session.resolve(ident.text).to_string())
                .unwrap_or_else(|| "_".to_string());
            println!(
                "{}_{index} ({name}): {}",
                pad(1),
                fmt_ty(session, hir, tcx, decl.ty, 1)
            );
        }
        for (index, block) in body.basic_blocks.iter().enumerate() {
            println!("{}bb{index}: {block:#?}", pad(1));
        }
    }
}

struct DebugNameTable<'ast> {
    items: HashMap<AstNodeId, &'ast AstItem>,
    functions: HashMap<AstNodeId, &'ast AstFunction>,
    generics: HashMap<AstNodeId, &'ast AstGeneric>,
    params: HashMap<AstNodeId, &'ast AstParam>,
    self_params: HashMap<AstNodeId, &'ast AstSelfParam>,
    bindings: HashMap<AstNodeId, AstIdent>,
    owners: Vec<AstNodeId>,
    current_item: Option<AstNodeId>,
}

impl<'ast> DebugNameTable<'ast> {
    fn new() -> Self {
        Self {
            items: HashMap::new(),
            functions: HashMap::new(),
            generics: HashMap::new(),
            params: HashMap::new(),
            self_params: HashMap::new(),
            bindings: HashMap::new(),
            owners: Vec::new(),
            current_item: None,
        }
    }
}

impl<'ast> AstVisitor<'ast> for DebugNameTable<'ast> {
    fn visit_item(&mut self, item: &'ast AstItem) {
        self.items.insert(item.id, item);
        self.current_item = Some(item.id);
        visit::walk_item(self, item);
    }

    fn visit_function(&mut self, f: &'ast AstFunction) {
        self.functions.insert(f.id, f);
        visit::walk_function(self, f);
    }

    fn visit_generic(&mut self, g: &'ast AstGeneric) {
        self.generics.insert(g.id, g);
        self.owners.push(g.id);
        visit::walk_generic(self, g);
    }

    fn visit_impl_block(&mut self, e: &'ast AstImplBlock) {
        let item_id = self
            .current_item
            .expect("visit_impl_block is reached only through visit_item, which sets current_item");
        self.owners.push(item_id);
        visit::walk_impl_block(self, e);
    }

    fn visit_param(&mut self, p: &'ast AstParam) {
        self.params.insert(p.id, p);
        visit::walk_param(self, p);
    }

    fn visit_self_param(&mut self, p: &'ast AstSelfParam) {
        self.self_params.insert(p.id, p);
    }

    fn visit_pat(&mut self, p: &'ast AstPat) {
        if let AstPatKind::Binding(name) = &p.kind {
            self.bindings.insert(p.id, *name);
        }
        visit::walk_pat(self, p);
    }

    fn visit_ty(&mut self, t: &'ast AstTy) {
        self.owners.push(t.id);
        visit::walk_ty(self, t);
    }

    fn visit_expr(&mut self, e: &'ast AstExpr) {
        self.owners.push(e.id);
        visit::walk_expr(self, e);
    }
}

fn res_location(session: &Session, span: SrcSpan) -> String {
    match session.file_containing(span.begin()) {
        Some(file) => {
            let (line, col) = file.line_col(span.begin());
            format!("{}:{line}:{col}", file.name)
        }
        None => "<unknown>".to_string(),
    }
}

fn fmt_named(session: &Session, kind: &str, name: Symbol, span: SrcSpan) -> String {
    format!(
        "{kind} `{}` ({})",
        session.resolve(name),
        res_location(session, span)
    )
}

fn fmt_ty_def(session: &Session, names: &DebugNameTable, kind: &str, id: AstNodeId) -> String {
    let item =
        names.items.get(&id).copied().unwrap_or_else(|| {
            panic!("a `TyDef::{kind}` names an item the AST walk should collect")
        });
    let name = match &item.kind {
        AstItemKind::Struct(s) => s.name,
        AstItemKind::Enum(e) => e.name,
        AstItemKind::Trait(t) => t.name,
        other => {
            panic!("a `TyDef::{kind}` should name a struct, enum, or trait item, got {other:?}")
        }
    };
    fmt_named(session, kind, name.text, name.span)
}

fn fmt_res(session: &Session, names: &DebugNameTable, _ast: &Ast, res: NameResRes) -> String {
    match res {
        NameResRes::Err => "Err".to_string(),
        NameResRes::Function(id) => {
            if let Some(item) = names.items.get(&id).copied() {
                let AstItemKind::Function(f) = &item.kind else {
                    panic!(
                        "a `Res::Function` should name a function item, got {:?}",
                        item.kind
                    );
                };
                return fmt_named(session, "Function", f.name.text, f.name.span);
            }
            let f = names
                .functions
                .get(&id)
                .copied()
                .expect("a `Res::Function` names a function the AST walk should collect");
            fmt_named(session, "Function", f.name.text, f.name.span)
        }
        NameResRes::Local(NameResLocal::Param(id)) => {
            let p = names
                .params
                .get(&id)
                .copied()
                .expect("a `Local::Param` names a parameter the AST walk should collect");
            fmt_named(session, "Param", p.name.text, p.name.span)
        }
        NameResRes::Local(NameResLocal::SelfParam(id)) => {
            let p =
                names.self_params.get(&id).copied().expect(
                    "a `Local::SelfParam` names a self parameter the AST walk should collect",
                );
            format!("SelfParam `self` ({})", res_location(session, p.span))
        }
        NameResRes::Local(NameResLocal::Variable(id)) => {
            let name = names
                .bindings
                .get(&id)
                .copied()
                .expect("a `Local::Variable` names a binding the AST walk should collect");
            fmt_named(session, "Variable", name.text, name.span)
        }
        NameResRes::Type(ty) => fmt_res_type(session, names, ty),
        // Rendered as the spelling plus what it stands for, since that pairing is the whole
        // reason `SelfTy` is a variant of its own rather than a `Type`.
        NameResRes::SelfTy(ty) => format!("SelfTy `Self` -> {}", fmt_res_type(session, names, ty)),
    }
}

fn fmt_res_type(session: &Session, names: &DebugNameTable, ty: NameResType) -> String {
    match ty {
        NameResType::Prim(prim) => format!("{prim:?}"),
        NameResType::Generic(id) => {
            let g = names
                .generics
                .get(&id)
                .copied()
                .expect("a `Type::Generic` names a generic the AST walk should collect");
            fmt_named(session, "Generic", g.name.text, g.name.span)
        }
        NameResType::Def(TyDef::Struct(id)) => fmt_ty_def(session, names, "Struct", id),
        NameResType::Def(TyDef::Enum(id)) => fmt_ty_def(session, names, "Enum", id),
        NameResType::Def(TyDef::Trait(id)) => fmt_ty_def(session, names, "Trait", id),
    }
}

pub fn nameres_to_string(session: &Session, ast: &Ast, results: &NameResolutions) -> String {
    let mut names = DebugNameTable::new();
    names.visit_module(ast.module(ast.root_id()), ast);

    let mut entries: Vec<(SrcSpan, &AstPath, NameResRes)> = names
        .owners
        .iter()
        .flat_map(|&owner| {
            results
                .entries(owner)
                .iter()
                .map(|(path, res)| (path.span(), path, *res))
        })
        .collect();
    entries.sort_by_key(|(span, _, _)| span.begin());

    let mut out = String::new();
    out.push_str("=== NameResolution results ===\n");
    for (span, path, res) in entries {
        let path_text = path
            .segments
            .iter()
            .map(|seg| session.resolve(seg.text))
            .collect::<Vec<_>>()
            .join("::");
        out.push_str(&format!(
            "{path_text} ({}) ->\n{}{}\n",
            res_location(session, span),
            pad(1),
            fmt_res(session, &names, ast, res)
        ));
    }
    out
}

pub fn print_nameres(session: &Session, ast: &Ast, results: &NameResolutions) {
    println!("{}", nameres_to_string(session, ast, results));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Mutability;
    use crate::nameres::PrimTy;
    use crate::testing::{first_function, lower_to_hir, named_def, session, typecheck_only};

    const SOURCE: &str = "
        trait Show<A> { }
        struct Point<A> { x: A, y: i32 }
        enum Choice { some: i32, none }
        impl<A> Point<A> with Show<A> { }
        fun f() { let c = |x: i32| { x }; }
    ";

    fn every_owner_kind_has_a_debug_name() {
        let hir = lower_to_hir(SOURCE);

        let seen: Vec<Resolved> = hir
            .def_ids()
            .map(|def| def_name(session(), &hir, def))
            .collect();

        for expected in ["Show", "Point", "Choice", "<impl>", "<closure>"] {
            assert!(
                seen.iter().any(|name| name.as_ref() == expected),
                "missing {expected:?} in {seen:?}"
            );
        }
    }

    #[test]
    fn every_type_kind_has_a_debug_rendering() {
        every_owner_kind_has_a_debug_name();

        let (hir, mut tcx, _types) = typecheck_only(SOURCE);
        let point = named_def(&hir, "Point");
        let show = named_def(&hir, "Show");
        let generic = match hir.def(point) {
            OwnerNode::Struct(point) => point.generics[0],
            _ => panic!("Point is a struct"),
        };
        let i32_ty = tcx.mk_prim(PrimTy::I32);
        let bool_ty = tcx.mk_prim(PrimTy::Bool);
        let generic_ty = tcx.mk_generic(generic);
        let adt = tcx.mk_adt(point, vec![generic_ty]);
        let ref_ty = tcx.mk_ref(i32_ty, Mutability::Immutable);
        let any = tcx.mk_any(i32_ty);
        let iso = tcx.mk_iso(i32_ty);
        let tuple = tcx.mk_tuple(vec![i32_ty, bool_ty]);
        let array = tcx.mk_array(bool_ty, Some(4));
        let function = tcx.mk_fun(vec![i32_ty], Some(bool_ty));
        let unit_function = tcx.mk_fun(vec![i32_ty], None);
        let dyn_ty = tcx.mk_dyn(show, Vec::new());
        let generic_dyn = tcx.mk_dyn(show, vec![i32_ty]);
        let never = tcx.never();
        let unit = tcx.unit();
        let error = tcx.error();
        let var = tcx.next_infer_var();
        let self_ty = tcx.mk_self_param(show);
        let plain_adt = tcx.mk_adt(point, Vec::new());

        let tys = [
            var,
            i32_ty,
            plain_adt,
            adt,
            generic_ty,
            self_ty,
            ref_ty,
            any,
            iso,
            tuple,
            array,
            function,
            unit_function,
            dyn_ty,
            generic_dyn,
            never,
            unit,
            error,
        ];

        for ty in tys {
            let text = fmt_ty(session(), &hir, &tcx, ty, 0);
            assert!(!text.is_empty(), "{ty:?} rendered as an empty string");
        }
    }

    #[test]
    fn a_long_snippet_is_truncated() {
        let text = "a".repeat(MAX_SNIPPET_LEN + 10);
        let rendered = snippet(&text);

        assert!(rendered.ends_with("..."), "{rendered}");
        assert_eq!(rendered.chars().count(), MAX_SNIPPET_LEN + 3);
    }

    #[test]
    fn a_short_snippet_is_squashed_to_one_line() {
        assert_eq!(snippet("  a\n  b  "), "a b");
    }

    #[test]
    fn statements_have_a_node_kind_name() {
        let hir = lower_to_hir("fun f() { let x = 1; }");
        let function = first_function(&hir);
        let block = hir.function(function).block.expect("f has a body");
        let statement = hir.block(block).stmts[0];

        let kind = node_kind(hir.node(statement.into()));

        assert!(kind.starts_with("Stmt::"), "{kind}");
    }

    #[test]
    fn an_unfiltered_hir_dump_prints_the_debug_arena() {
        let hir = lower_to_hir("struct S { value: i32 }");

        print_hir(session(), &hir, EmitFilter::All);
    }
}
