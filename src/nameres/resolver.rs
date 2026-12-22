use crate::ast::visit::{self, Visitor};
use crate::ast::{
    AccessArgs, Arm, Ast, Block, Bound, ClosureParam, Enum, Expr, ExprKind, Function, Generic,
    Ident, ImplBlock, Item, NodeId, Pat, PatKind, Path, Payload, PayloadField, Stmt, StmtKind,
    Struct, Trait, Ty, TyKind,
};
use crate::diagnostics::nameres::{
    report_conflict, report_duplicate_bound, report_not_found, report_self_impl,
};
use crate::driver::source::SrcSpan;
use crate::nameres::res::{LocalRes, Res, TyDefRes, TypeRes};
use crate::nameres::results::NameResolutions;
use crate::nameres::symbol_table::SymbolTable;
use crate::session::Session;

pub(super) struct Resolver<'ast> {
    session: &'ast Session,
    pub(super) table: SymbolTable<'ast>,
    results: NameResolutions,
    /// This is used as `from` in lookups SymbolTable
    current_module: NodeId,
    /// The `Item` currently being considered
    current_item: Option<NodeId>,
}

pub fn resolve(session: &Session, ast: &Ast) -> NameResolutions {
    let mut r = Resolver::new(session, SymbolTable::new(session, ast), ast.root_id());

    for mod_id in ast.mod_ids() {
        r.current_module = mod_id;
        r.resolve_module(ast, mod_id);
    }

    let lang_items = crate::langitems::ast::collect(session, &r.table, ast.root_id());
    r.results.lang_items = lang_items;
    r.results
}

impl<'ast> Resolver<'ast> {
    pub(super) fn new(
        session: &'ast Session,
        table: SymbolTable<'ast>,
        current_module: NodeId,
    ) -> Self {
        Resolver {
            session,
            table,
            results: NameResolutions::new(),
            current_module,
            current_item: None,
        }
    }

    fn resolve_module(&mut self, ast: &'ast Ast, module_id: NodeId) {
        for item in &ast.module(module_id).items {
            self.visit_item(item);
        }
    }

    fn within_scope<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.table.push_scope();
        let result = f(self);
        self.table.pop_scope();
        result
    }

    fn within_generics<R>(
        &mut self,
        generics: &'ast [Generic],
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.push_generics(generics);
        let result = f(self);
        self.table.pop_generics();
        result
    }

    fn within_self_type<R>(&mut self, ty: TypeRes, f: impl FnOnce(&mut Self) -> R) -> R {
        self.table.insert_self(ty);
        let result = f(self);
        self.table.pop_self();
        result
    }

    fn push_generics(&mut self, generics: &'ast [Generic]) {
        self.table.push_generics();
        for g in generics {
            if self.table.lookup_generic_locally(g.name.text).is_some() {
                report_conflict(self.session, g.name);
                continue;
            }
            self.table
                .insert_generic(g.name.text, TypeRes::Generic(g.id));
            self.resolve_bounds(g);
        }
    }

    fn resolve_bounds(&mut self, g: &'ast Generic) {
        let Some(bounds) = &g.bounds else {
            return;
        };
        let mut seen: Vec<&'ast Bound> = Vec::new();
        for bound in bounds {
            let duplicate = seen
                .iter()
                .any(|other| other.path == bound.path && self.same_bound_args(other, bound));
            if duplicate {
                report_duplicate_bound(
                    self.session,
                    *bound
                        .path
                        .segments
                        .last()
                        .expect("a path always has at least one segment"),
                );
                continue;
            }
            seen.push(bound);
            if self.results.get(g.id, &bound.path).is_none() {
                let res = self
                    .table
                    .lookup_type_path(self.current_module, &bound.path);
                self.results.record(g.id, bound.path.clone(), res);
            }
            for arg in &bound.args {
                self.visit_ty(arg);
            }
        }
    }

    fn same_bound_args(&self, a: &Bound, b: &Bound) -> bool {
        a.args.len() == b.args.len()
            && a.args
                .iter()
                .zip(&b.args)
                .all(|(x, y)| self.session.text_of(x.span) == self.session.text_of(y.span))
    }

    fn visit_record_fields(&mut self, fields: &'ast [PayloadField<Expr>]) {
        for field in fields {
            match &field.value {
                Some(value) => self.visit_expr(value),
                None => {
                    let path = Path::from(field.name);
                    let res = match self.table.probe_value_path(self.current_module, &path) {
                        Some(res) => res,
                        None => {
                            let suggestions =
                                self.table.suggest_value_names(self.current_module, &path);
                            report_not_found(self.session, field.name, &suggestions);
                            Res::Err
                        }
                    };
                    self.results.record(field.id, path, res);
                }
            }
        }
    }

    fn visit_record_pat_fields(&mut self, fields: &'ast [PayloadField<Pat>]) {
        for field in fields {
            match &field.value {
                Some(value) => self.visit_pat(value),
                None => self
                    .table
                    .insert_local(field.name, LocalRes::Variable(field.id)),
            }
        }
    }

    fn resolve_access_base(&mut self, base: &'ast Expr) {
        match &base.kind {
            ExprKind::Path(path) => {
                let res = match self.table.probe_value_path(self.current_module, path) {
                    Some(res) => res,
                    None => self.table.lookup_type_path(self.current_module, path),
                };
                self.results.record(base.id, path.clone(), res);
            }
            ExprKind::SelfKw => {
                let res = self.table.lookup_self_res(base.span);
                self.results
                    .record(base.id, Path::self_kw(self.session, base.span), res);
            }
            _ => self.visit_expr(base),
        }
    }

    fn visit_expr_payload(&mut self, payload: &'ast Payload<Expr>) {
        match payload {
            Payload::None => {}
            Payload::Single(value) => self.visit_expr(value),
            Payload::Record(fields) => self.visit_record_fields(fields),
        }
    }

    fn visit_pat_payload(&mut self, payload: &'ast Payload<Pat>) {
        match payload {
            Payload::None => {}
            Payload::Single(value) => self.visit_pat(value),
            Payload::Record(fields) => self.visit_record_pat_fields(fields),
        }
    }
}

fn ident_for_lowercase_self(session: &Session, span: SrcSpan) -> Ident {
    Ident {
        text: session.intern("self"),
        span,
    }
}

impl<'ast> Visitor<'ast> for Resolver<'ast> {
    fn visit_item(&mut self, item: &'ast Item) {
        self.current_item = Some(item.id);
        visit::walk_item(self, item);
    }

    fn visit_function(&mut self, f: &'ast Function) {
        self.within_generics(&f.generics, |r| {
            for p in &f.params {
                r.visit_param(p);
            }
            if let Some(ret) = &f.ret {
                r.visit_ty(ret);
            }

            r.within_scope(|r| {
                if let Some(self_param) = &f.self_param {
                    r.table.insert_local(
                        ident_for_lowercase_self(r.session, self_param.span),
                        LocalRes::SelfParam(self_param.id),
                    );
                }
                for p in &f.params {
                    r.table.insert_local(p.name, LocalRes::Param(p.id));
                }
                if let Some(block) = &f.block {
                    r.visit_block(block);
                }
            });
        });
    }

    fn visit_struct(&mut self, s: &'ast Struct) {
        let item_id = self
            .current_item
            .expect("visit_struct is reached only through visit_item, which sets current_item");
        self.within_self_type(TypeRes::Def(TyDefRes::Struct(item_id)), |r| {
            r.within_generics(&s.generics, |r| visit::walk_struct(r, s));
        });
    }

    fn visit_enum(&mut self, e: &'ast Enum) {
        let item_id = self
            .current_item
            .expect("visit_enum is reached only through visit_item, which sets current_item");
        self.within_self_type(TypeRes::Def(TyDefRes::Enum(item_id)), |r| {
            r.within_generics(&e.generics, |r| visit::walk_enum(r, e));
        });
    }

    fn visit_trait(&mut self, t: &'ast Trait) {
        let item_id = self
            .current_item
            .expect("visit_trait is reached only through visit_item, which sets current_item");
        self.within_self_type(TypeRes::Def(TyDefRes::Trait(item_id)), |r| {
            r.within_generics(&t.generics, |r| visit::walk_trait(r, t));
        });
    }

    fn visit_impl_block(&mut self, e: &'ast ImplBlock) {
        let item_id = self
            .current_item
            .expect("visit_impl_block is reached only through visit_item, which sets current_item");

        self.within_generics(&e.impl_generics, |r| {
            if let Some(trait_path) = &e.trait_path {
                let self_ty_names_itself = match &e.self_ty.kind {
                    TyKind::Path { path, .. } => path == trait_path,
                    _ => false,
                };
                if self_ty_names_itself {
                    report_self_impl(
                        r.session,
                        *trait_path
                            .segments
                            .last()
                            .expect("a path always has at least one segment"),
                    );
                } else {
                    let trait_res = r.table.lookup_type_path(r.current_module, trait_path);
                    r.results.record(item_id, trait_path.clone(), trait_res);
                }
            }

            r.visit_ty(&e.self_ty);
            let self_res = match &e.self_ty.kind {
                TyKind::Path { path, .. } => r.results.get(e.self_ty.id, path),
                TyKind::SelfTy => r
                    .results
                    .get(e.self_ty.id, &Path::self_kw(r.session, e.self_ty.span)),
                _ => None,
            };

            let pushed_self = match self_res {
                Some(Res::Type(ty @ (TypeRes::Def(_) | TypeRes::Prim(_)))) => {
                    r.table.insert_self(ty);
                    true
                }
                Some(Res::Err) => {
                    r.table.insert_self_unresolved();
                    true
                }
                None if !matches!(e.self_ty.kind, TyKind::Path { .. }) => {
                    r.table.insert_self_unresolved();
                    true
                }
                _ => false,
            };

            if let Some(generics) = &e.trait_generics {
                for ty in generics {
                    r.visit_ty(ty);
                }
            }
            for associated in &e.associated_types {
                r.visit_ty(&associated.ty);
            }
            for m in &e.methods {
                r.visit_function(m);
            }

            if pushed_self {
                r.table.pop_self();
            }
        });
    }

    //------------------------------------------------------------------------

    fn visit_ty(&mut self, ty: &'ast Ty) {
        match &ty.kind {
            TyKind::Path { path, .. } => {
                let res = self.table.lookup_type_path(self.current_module, path);
                self.results.record(ty.id, path.clone(), res);
            }
            TyKind::SelfTy => {
                let res = self.table.lookup_self_res(ty.span);
                self.results
                    .record(ty.id, Path::self_kw(self.session, ty.span), res);
            }
            TyKind::Dyn { path, .. } => {
                let res = self.table.lookup_dyn_path(self.current_module, path);
                self.results.record(ty.id, path.clone(), res);
            }
            TyKind::ImplTrait(bounds) => {
                for bound in bounds {
                    let res = self
                        .table
                        .lookup_type_path(self.current_module, &bound.path);
                    self.results.record(ty.id, bound.path.clone(), res);
                }
            }
            TyKind::Projection {
                trait_path: Some(path),
                ..
            } => {
                let res = self.table.lookup_type_path(self.current_module, path);
                self.results.record(ty.id, path.clone(), res);
            }
            TyKind::Ref { .. }
            | TyKind::Any(_)
            | TyKind::Iso(_)
            | TyKind::Tuple(_)
            | TyKind::Array { .. }
            | TyKind::Function { .. }
            | TyKind::Projection {
                trait_path: None, ..
            }
            | TyKind::Error => {}
        }
        visit::walk_ty(self, ty);
    }

    // ------------------------------------------------------------------------

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match &expr.kind {
            ExprKind::Path(path) => {
                let res = match self.table.probe_value_path(self.current_module, path) {
                    Some(res) => res,
                    None => match self
                        .table
                        .probe_associated_function(self.current_module, path)
                    {
                        Some(method) => Res::Function(method),
                        None => {
                            let suggestions =
                                self.table.suggest_value_names(self.current_module, path);
                            report_not_found(
                                self.session,
                                *path
                                    .segments
                                    .last()
                                    .expect("a path always has at least one segment"),
                                &suggestions,
                            );
                            Res::Err
                        }
                    },
                };
                self.results.record(expr.id, path.clone(), res);
            }
            ExprKind::SelfKw => {
                report_not_found(self.session, Ident::self_kw(self.session, expr.span), &[]);
                self.results
                    .record(expr.id, Path::self_kw(self.session, expr.span), Res::Err);
            }
            ExprKind::Ctor { path, payload } => {
                match path {
                    Some(path) => {
                        let res = self.table.lookup_type_path(self.current_module, path);
                        self.results.record(expr.id, path.clone(), res);
                    }
                    None => {
                        // The elided form, `.{ a: 1 }`, takes its type from context.
                    }
                }
                self.visit_record_fields(payload);
                return;
            }
            ExprKind::Access { base, args, .. } => {
                // We defer to after typeck
                self.resolve_access_base(base);
                match args {
                    AccessArgs::None => {}
                    AccessArgs::Call(args) => {
                        for arg in args {
                            self.visit_expr(arg);
                        }
                    }
                    AccessArgs::Record(fields) => self.visit_record_fields(fields),
                }
                return;
            }
            ExprKind::Variant { payload, .. } => {
                // We defer to after typeck
                self.visit_expr_payload(payload);
                return;
            }
            ExprKind::IfLet { .. } => {
                self.within_scope(|r| visit::walk_expr(r, expr));
                return;
            }
            _ => {}
        }
        visit::walk_expr(self, expr);
    }

    fn visit_block(&mut self, block: &'ast Block) {
        self.within_scope(|r| visit::walk_block(r, block));
    }

    fn visit_arm(&mut self, arm: &'ast Arm) {
        self.within_scope(|r| visit::walk_arm(r, arm));
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match &stmt.kind {
            StmtKind::While { .. } | StmtKind::WhileLet { .. } | StmtKind::For { .. } => {
                self.within_scope(|r| visit::walk_stmt(r, stmt));
            }
            _ => visit::walk_stmt(self, stmt),
        }
    }

    fn visit_pat(&mut self, pat: &'ast Pat) {
        match &pat.kind {
            PatKind::Binding(name) => {
                self.table.insert_local(*name, LocalRes::Variable(pat.id));
            }
            PatKind::Variant { payload, .. } => {
                self.visit_pat_payload(payload);
                return;
            }
            PatKind::Struct { path, fields, .. } => {
                let res = self.table.lookup_type_path(self.current_module, path);
                self.results.record(pat.id, path.clone(), res);
                self.visit_record_pat_fields(fields);
                return;
            }
            _ => {}
        }
        visit::walk_pat(self, pat);
    }

    fn visit_closure(
        &mut self,
        params: &'ast [ClosureParam],
        ret: Option<&'ast Ty>,
        body: &'ast Expr,
    ) {
        self.within_scope(|r| visit::walk_closure(r, params, ret, body));
    }

    fn visit_closure_param(&mut self, p: &'ast ClosureParam) {
        self.table.insert_local(p.name, LocalRes::Param(p.id));
        visit::walk_closure_param(self, p);
    }
}
