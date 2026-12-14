use std::collections::HashMap;

use crate::ast::{BinaryOp, Ident, Literal, Mutability, UnaryOp};
use crate::diagnostics::nameres::{report_dyn_not_trait, report_self_unavailable};
use crate::diagnostics::typeck::lower_ty::{
    report_arg_count, report_array_len_division_by_zero, report_array_len_negative,
    report_array_len_not_constant, report_array_len_not_usize, report_array_len_overflow,
    report_associated_type_base_not_self, report_associated_type_base_not_trait,
    report_associated_type_not_implemented, report_impl_trait_not_return_position,
    report_self_cycle, report_trait_as_ty, report_unknown_associated_type,
};
use crate::driver::source::SrcSpan;
use crate::hir::{
    DefId, ExprId, ExprKind as HirExprKind, Hir, HirId, OwnerNode, Res, TyDef, TyId,
    TyKind as HirTyKind, Type,
};
use crate::nameres::PrimTy;
use crate::typeck::Typeck;
use crate::typeck::ty::{Ty, TyKind};

mod checks;

use checks::check_no_args;

impl<'hir> Typeck<'hir> {
    pub fn lower_ty(&mut self, id: TyId) -> Ty {
        let ty = self.hir.ty(id);
        let span = ty.span;

        let lowered = match &ty.kind {
            HirTyKind::Path { path, args } => {
                let (res, args) = (path.res, args.clone());
                self.lower_base(id, res, &args, span)
            }
            HirTyKind::SelfTy(args) => {
                let args = args.clone();
                self.lower_self_ty(id, &args, span)
            }
            HirTyKind::Ref { base, mutability } => self.lower_ref(*base, *mutability),
            HirTyKind::Any(base) => self.lower_any(*base),
            HirTyKind::Iso(base) => self.lower_iso(*base),
            HirTyKind::Tuple(elems) => {
                let elems = elems.clone();
                self.lower_tuple(&elems)
            }
            HirTyKind::Array { elem, len } => self.lower_array(*elem, *len),
            HirTyKind::Function { params, ret } => {
                let (params, ret) = (params.clone(), *ret);
                self.lower_function(&params, ret)
            }
            HirTyKind::Dyn { path, args } => {
                let (res, args) = (path.res, args.clone());
                self.lower_dyn(id, res, &args, span)
            }
            HirTyKind::ImplTrait(bounds) => {
                let bounds = bounds.clone();
                self.lower_impl_trait(id, &bounds, span)
            }
            HirTyKind::Projection {
                base,
                trait_path,
                name,
            } => {
                let (base, trait_path, name) = (*base, trait_path.clone(), *name);
                self.lower_projection(id, base, trait_path, name, span)
            }
            HirTyKind::Error => self.tcx.error(),
        };

        self.results.types.record(id.into(), lowered);
        lowered
    }

    pub fn lower_tys(&mut self, ids: &[TyId]) -> Vec<Ty> {
        ids.iter().map(|&id| self.lower_ty(id)).collect()
    }

    fn lower_self_ty(&mut self, id: TyId, args: &[TyId], span: SrcSpan) -> Ty {
        check_no_args(self.session, args, span, "`Self`");
        self.self_ty(id.owner(), span)
    }

    fn lower_projection(
        &mut self,
        id: TyId,
        base: TyId,
        trait_path: Option<crate::hir::Path>,
        name: Ident,
        span: SrcSpan,
    ) -> Ty {
        let Some(trait_path) = trait_path else {
            return self.lower_self_projection(id, base, name, span);
        };

        let trait_def = match trait_path.res {
            Res::Type(Type::Def(TyDef::Trait(trait_def))) => trait_def,
            Res::Err => return self.tcx.error(),
            _ => {
                report_associated_type_base_not_trait(self.session, span);
                return self.tcx.error();
            }
        };

        if !self
            .hir
            .trait_(trait_def)
            .associated_types
            .iter()
            .any(|associated| associated.name.text == name.text)
        {
            let name = self.session.resolve(name.text).to_string();
            report_unknown_associated_type(self.session, &name, span);
            return self.tcx.error();
        }

        if matches!(self.hir.ty(base).kind, HirTyKind::SelfTy(_)) {
            return self.lower_projection_on_self(id, trait_def, name, span);
        }

        let base_ty = self.lower_ty(base);
        if let Some(ty) = self.associated_type_from_impl(base_ty, trait_def, name) {
            return ty;
        }

        let base_is_open = crate::typeck::ty::visitor::any_ty(&self.tcx, base_ty, |tcx, ty| {
            matches!(tcx.kind(ty), TyKind::Generic(_))
        });
        if base_is_open {
            return self.trait_associated_parameter(trait_def, name, span);
        }

        report_associated_type_not_implemented(self.session, span);
        self.tcx.error()
    }

    fn lower_self_projection(&mut self, id: TyId, base: TyId, name: Ident, span: SrcSpan) -> Ty {
        if !matches!(self.hir.ty(base).kind, HirTyKind::SelfTy(_)) {
            report_associated_type_base_not_self(self.session, span);
            return self.tcx.error();
        }

        let Some(introducer) = self.self_introducer(id.owner(), span) else {
            return self.tcx.error();
        };

        self.projection_from_introducer(introducer, name, span)
    }

    fn lower_projection_on_self(
        &mut self,
        id: TyId,
        trait_def: DefId,
        name: Ident,
        span: SrcSpan,
    ) -> Ty {
        let Some(introducer) = self.self_introducer(id.owner(), span) else {
            return self.tcx.error();
        };

        let introduces_the_trait = match self.hir.def(introducer) {
            OwnerNode::Trait(_) => introducer == trait_def,
            OwnerNode::ImplBlock(impl_block) => impl_block
                .trait_path
                .as_ref()
                .is_some_and(|path| path.res == Res::Type(Type::Def(TyDef::Trait(trait_def)))),
            _ => false,
        };
        if introduces_the_trait {
            self.projection_from_introducer(introducer, name, span)
        } else {
            self.trait_associated_parameter(trait_def, name, span)
        }
    }

    fn projection_from_introducer(&mut self, introducer: DefId, name: Ident, span: SrcSpan) -> Ty {
        match self.hir.def(introducer) {
            OwnerNode::Trait(trait_) => {
                match trait_
                    .associated_types
                    .iter()
                    .find(|associated| associated.name.text == name.text)
                {
                    Some(associated) => self.tcx.mk_generic(associated.parameter),
                    None => {
                        let name = self.session.resolve(name.text).to_string();
                        report_unknown_associated_type(self.session, &name, span);
                        self.tcx.error()
                    }
                }
            }
            OwnerNode::ImplBlock(impl_block) => {
                if let Some(definition) = impl_block
                    .associated_types
                    .iter()
                    .find(|definition| definition.name.text == name.text)
                {
                    let ty = definition.ty;
                    return self.lower_ty(ty);
                }

                if let Some(default) = self.trait_default_for(introducer, name) {
                    let self_ty = self.implemented_type(introducer);
                    return self.subst_sig_ty(default, &HashMap::new(), self_ty);
                }

                let name = self.session.resolve(name.text).to_string();
                report_unknown_associated_type(self.session, &name, span);
                self.tcx.error()
            }
            _ => unreachable!("only a trait or an impl block can declare an associated type"),
        }
    }

    fn trait_associated_parameter(&mut self, trait_def: DefId, name: Ident, span: SrcSpan) -> Ty {
        match self
            .hir
            .trait_(trait_def)
            .associated_types
            .iter()
            .find(|associated| associated.name.text == name.text)
        {
            Some(associated) => self.tcx.mk_generic(associated.parameter),
            None => {
                let name = self.session.resolve(name.text).to_string();
                report_unknown_associated_type(self.session, &name, span);
                self.tcx.error()
            }
        }
    }

    fn associated_type_from_impl(
        &mut self,
        base_ty: Ty,
        trait_def: DefId,
        name: Ident,
    ) -> Option<Ty> {
        let blocks: Vec<DefId> = self
            .hir
            .def_ids()
            .filter(|&def| matches!(self.hir.def(def), OwnerNode::ImplBlock(_)))
            .collect();

        for block in blocks {
            let (implements_trait, self_ty_id, generics, definition, default) = {
                let impl_block = self.hir.impl_block(block);
                let implements_trait = impl_block
                    .trait_path
                    .as_ref()
                    .is_some_and(|path| path.res == Res::Type(Type::Def(TyDef::Trait(trait_def))));
                let definition = impl_block
                    .associated_types
                    .iter()
                    .find(|definition| definition.name.text == name.text)
                    .map(|definition| definition.ty);
                let default = self
                    .hir
                    .trait_(trait_def)
                    .associated_types
                    .iter()
                    .find(|associated| associated.name.text == name.text)
                    .and_then(|associated| associated.default);
                (
                    implements_trait,
                    impl_block.self_ty,
                    impl_block.impl_generics.clone(),
                    definition,
                    default,
                )
            };

            if !implements_trait {
                continue;
            }

            let open = self.lower_ty(self_ty_id);
            let mut subst = HashMap::new();
            if !crate::typeck::traits::solve::match_ty(
                &self.tcx, &generics, open, base_ty, &mut subst,
            ) {
                continue;
            }

            if let Some(definition) = definition {
                let ty = self.lower_ty(definition);
                return Some(self.subst_ty(ty, &subst));
            }

            if let Some(default) = default {
                let ty = self.lower_ty(default);
                return Some(self.subst_sig_ty(ty, &subst, base_ty));
            }
        }

        None
    }

    fn trait_default_for(&mut self, block: DefId, name: Ident) -> Option<Ty> {
        let trait_def = self.trait_implemented_by(block)?;
        let default = self
            .hir
            .trait_(trait_def)
            .associated_types
            .iter()
            .find(|associated| associated.name.text == name.text)?
            .default?;
        Some(self.lower_ty(default))
    }

    fn trait_implemented_by(&self, block: DefId) -> Option<DefId> {
        let path = self.hir.impl_block(block).trait_path.as_ref()?;
        match path.res {
            Res::Type(Type::Def(TyDef::Trait(def))) => Some(def),
            _ => None,
        }
    }

    fn lower_ref(&mut self, base: TyId, mutability: Mutability) -> Ty {
        let base = self.lower_ty(base);
        self.tcx.mk_ref(base, mutability)
    }

    fn lower_any(&mut self, base: TyId) -> Ty {
        let base = self.lower_ty(base);
        self.tcx.mk_any(base)
    }

    fn lower_iso(&mut self, base: TyId) -> Ty {
        let base = self.lower_ty(base);
        self.tcx.mk_iso(base)
    }

    fn lower_tuple(&mut self, elems: &[TyId]) -> Ty {
        let elems = self.lower_tys(elems);
        self.tcx.mk_tuple(elems)
    }

    fn lower_array(&mut self, elem: TyId, len: Option<ExprId>) -> Ty {
        let elem = self.lower_ty(elem);
        let Some(len_id) = len else {
            return self.tcx.mk_array(elem, None);
        };

        let len_ty = self.check_ty(len_id);
        let usize_ty = self.tcx.mk_prim(PrimTy::Usize);
        if let Err(err) = self.unifier.unify(&self.tcx, usize_ty, len_ty) {
            report_array_len_not_usize(self.display_cx(), err, self.hir.expr(len_id).span);
        }
        match self.fold_array_len(len_id) {
            Some(len) => self.tcx.mk_array(elem, Some(len)),
            None => self.tcx.error(),
        }
    }

    fn lower_function(&mut self, params: &[TyId], ret: Option<TyId>) -> Ty {
        let lowered = self.lower_tys(params);
        for (&param_id, &param) in params.iter().zip(&lowered) {
            self.check_no_dyn(param, self.hir.ty(param_id).span);
        }
        let ret = ret.map(|ret| self.lower_return(ret));
        self.tcx.mk_fun(lowered, ret)
    }

    fn lower_return(&mut self, ret: TyId) -> Ty {
        let span = self.hir.ty(ret).span;
        let ret = self.lower_ty(ret);
        self.check_no_dyn(ret, span);
        ret
    }

    fn fold_array_len(&mut self, len_id: ExprId) -> Option<u64> {
        let value = self.fold_const_int(len_id)?;
        let span = self.hir.expr(len_id).span;
        match u64::try_from(value) {
            Ok(len) => Some(len),
            Err(_) => {
                report_array_len_negative(self.session, span);
                None
            }
        }
    }

    fn fold_const_int(&mut self, id: ExprId) -> Option<i128> {
        let expr = self.hir.expr(id);
        let span = expr.span;
        match &expr.kind {
            HirExprKind::Literal(Literal::Int { value, .. }) => {
                match self.session.resolve(*value).parse::<i128>() {
                    Ok(value) => Some(value),
                    Err(_) => {
                        report_array_len_overflow(self.session, span);
                        None
                    }
                }
            }
            HirExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => {
                let operand = *operand;
                let value = self.fold_const_int(operand)?;
                value.checked_neg().or_else(|| {
                    report_array_len_overflow(self.session, span);
                    None
                })
            }
            HirExprKind::Binary { op, lhs, rhs } => {
                let (op, lhs, rhs) = (*op, *lhs, *rhs);
                let lhs = self.fold_const_int(lhs);
                let rhs = self.fold_const_int(rhs);
                let (lhs, rhs) = (lhs?, rhs?);
                self.fold_const_binary(op, lhs, rhs, span)
            }
            _ => {
                report_array_len_not_constant(self.session, span);
                None
            }
        }
    }

    fn fold_const_binary(
        &mut self,
        op: BinaryOp,
        lhs: i128,
        rhs: i128,
        span: SrcSpan,
    ) -> Option<i128> {
        if matches!(op, BinaryOp::Div | BinaryOp::Rem) && rhs == 0 {
            report_array_len_division_by_zero(self.session, span);
            return None;
        }
        let folded = match op {
            BinaryOp::Add => lhs.checked_add(rhs),
            BinaryOp::Sub => lhs.checked_sub(rhs),
            BinaryOp::Mul => lhs.checked_mul(rhs),
            BinaryOp::Div => lhs.checked_div(rhs),
            BinaryOp::Rem => lhs.checked_rem(rhs),
            _ => {
                report_array_len_not_constant(self.session, span);
                return None;
            }
        };
        folded.or_else(|| {
            report_array_len_overflow(self.session, span);
            None
        })
    }

    fn lower_base(&mut self, id: TyId, res: Res, args: &[TyId], span: SrcSpan) -> Ty {
        match res {
            Res::Type(Type::Prim(prim)) => {
                check_no_args(self.session, args, span, "a primitive type");
                self.tcx.mk_prim(prim)
            }
            Res::Type(Type::Generic(param)) => {
                check_no_args(self.session, args, span, "a generic type parameter");
                self.tcx.mk_generic(param)
            }
            Res::Type(Type::Def(TyDef::Struct(def) | TyDef::Enum(def))) => {
                let arity = match self.hir.def(def) {
                    OwnerNode::Struct(struct_) => struct_.generics.len(),
                    OwnerNode::Enum(enum_) => enum_.generics.len(),
                    _ => unreachable!("a TyDef::Struct/Enum always names a Struct/Enum owner"),
                };
                self.lower_def(def, arity, args, span, id.owner())
            }
            Res::Type(Type::Def(TyDef::Trait(_))) => {
                report_trait_as_ty(self.session, span);
                self.tcx.error()
            }
            Res::Err => self.tcx.error(),
            Res::Local(_) | Res::Function(_) => {
                unreachable!(
                    "name resolution never resolves a type-position path to a local, a \
                     function, or a module"
                )
            }
            Res::SelfTy(_) => {
                unreachable!(
                    "a literal `Self` in type position lowers straight to `HirTyKind::SelfTy`, \
                     never to `HirTyKind::Path` with `Res::SelfTy`"
                )
            }
        }
    }

    fn lower_def(
        &mut self,
        def: DefId,
        arity: usize,
        args: &[TyId],
        span: SrcSpan,
        owner: DefId,
    ) -> Ty {
        if args.len() != arity {
            report_arg_count(self.session, span, arity, args.len());
            return self.tcx.error();
        }

        let lowered_args = self.lower_tys(args);
        if !self.check_no_any_args(args, &lowered_args) {
            return self.tcx.error();
        }
        if !self.check_no_dyn_args(args, &lowered_args) {
            return self.tcx.error();
        }
        self.register_bound_obligations(def, &lowered_args, span, owner);
        self.tcx.mk_adt(def, lowered_args)
    }

    fn lower_dyn(&mut self, id: TyId, res: Res, args: &[TyId], span: SrcSpan) -> Ty {
        match res {
            Res::Type(Type::Def(TyDef::Trait(trait_def))) => {
                if !self.check_explicit_arg_count(trait_def, args.len(), span) {
                    return self.tcx.error();
                }
                let mut args = self.lower_tys(args);
                for _ in &self.hir.trait_(trait_def).associated_types {
                    args.push(self.tcx.next_infer_var());
                }
                self.register_bound_obligations(trait_def, &args, span, id.owner());
                self.tcx.mk_dyn(trait_def, args)
            }
            Res::Err => self.tcx.error(),
            _ => {
                report_dyn_not_trait(self.session, span);
                self.tcx.error()
            }
        }
    }

    fn lower_impl_trait(&mut self, id: TyId, bounds: &[crate::hir::Bound], span: SrcSpan) -> Ty {
        let is_return_position = matches!(
            self.hir.def(id.owner()),
            OwnerNode::Function(function) if function.ret == Some(id)
        );
        if !is_return_position {
            report_impl_trait_not_return_position(self.session, span);
            return self.tcx.error();
        }

        let hidden = self.tcx.next_infer_var();
        for bound in bounds {
            self.register_impl_trait_bound(hidden, bound, span, id.owner());
        }
        hidden
    }

    pub fn self_ty(&mut self, owner: DefId, span: SrcSpan) -> Ty {
        let Some(introducer) = self.self_introducer(owner, span) else {
            return self.tcx.error();
        };
        if let Some(ty) = self.results.types.ty_of_def(introducer) {
            return ty;
        }
        let self_ty = self.compute_self_ty(introducer, span);
        self.results.types.record_def(introducer, self_ty);
        self_ty
    }

    fn self_introducer(&mut self, owner: DefId, span: SrcSpan) -> Option<DefId> {
        let mut introducer = owner;
        loop {
            if matches!(
                self.hir.def(introducer),
                OwnerNode::Struct(_)
                    | OwnerNode::Enum(_)
                    | OwnerNode::Trait(_)
                    | OwnerNode::ImplBlock(_)
            ) {
                return Some(introducer);
            }
            match self.hir.parent(introducer) {
                Some(parent) => introducer = parent,
                None => {
                    report_self_unavailable(self.session, span);
                    return None;
                }
            }
        }
    }

    fn compute_self_ty(&mut self, introducer: DefId, span: SrcSpan) -> Ty {
        match self.hir.def(introducer) {
            OwnerNode::Struct(struct_) => {
                let params = struct_.generics.clone();
                self.adt_of_own_params(introducer, &params)
            }
            OwnerNode::Enum(enum_) => {
                let params = enum_.generics.clone();
                self.adt_of_own_params(introducer, &params)
            }
            OwnerNode::Trait(_) => self.tcx.mk_self_param(introducer),
            OwnerNode::ImplBlock(impl_block) => {
                if mentions_self(self.hir, impl_block.self_ty) {
                    report_self_cycle(self.session, span);
                    return self.tcx.error();
                }
                self.impl_self_ty(impl_block.self_ty, span)
            }
            _ => unreachable!("only a struct, enum, trait, or impl block introduces a `Self`"),
        }
    }

    fn impl_self_ty(&mut self, self_ty_id: TyId, span: SrcSpan) -> Ty {
        let Some((adt_res, hir_args)) = self.impl_self_path(self_ty_id) else {
            let self_ty = self.lower_ty(self_ty_id);
            return self.check_impl_header_type(self_ty_id, self_ty);
        };

        let args = self.lower_tys(&hir_args);
        if !self.check_no_reference_args(&hir_args, &args)
            || !self.check_no_any_args(&hir_args, &args)
            || !self.check_no_dyn_args(&hir_args, &args)
        {
            return self.tcx.error();
        }
        match adt_res {
            Res::Type(Type::Def(tydef)) => self.tcx.mk_adt(tydef.def_id(), args),
            Res::Type(Type::Prim(prim)) => {
                check_no_args(self.session, &hir_args, span, "a primitive type");
                self.tcx.mk_prim(prim)
            }
            _ => self.tcx.error(),
        }
    }

    fn check_impl_header_type(&mut self, id: TyId, ty: Ty) -> Ty {
        if !self.check_no_any_args(&[id], &[ty]) || !self.check_no_dyn_args(&[id], &[ty]) {
            return self.tcx.error();
        }
        ty
    }

    fn impl_self_path(&self, self_ty_id: TyId) -> Option<(Res, Vec<TyId>)> {
        match &self.hir.ty(self_ty_id).kind {
            HirTyKind::Path { path, args } => Some((path.res, args.clone())),
            _ => None,
        }
    }

    fn adt_of_own_params(&mut self, def: DefId, params: &[HirId]) -> Ty {
        let args = params.iter().map(|&id| self.tcx.mk_generic(id)).collect();
        self.tcx.mk_adt(def, args)
    }
}

fn mentions_self(hir: &Hir, id: TyId) -> bool {
    match &hir.ty(id).kind {
        HirTyKind::SelfTy(_) => true,
        HirTyKind::Path { args, .. } | HirTyKind::Dyn { args, .. } => {
            args.iter().any(|&arg| mentions_self(hir, arg))
        }
        HirTyKind::Ref { base, .. }
        | HirTyKind::Any(base)
        | HirTyKind::Iso(base)
        | HirTyKind::Projection { base, .. } => mentions_self(hir, *base),
        HirTyKind::Tuple(elems) => elems.iter().any(|&elem| mentions_self(hir, elem)),
        HirTyKind::Array { elem, .. } => mentions_self(hir, *elem),
        HirTyKind::ImplTrait(bounds) => bounds
            .iter()
            .any(|bound| bound.args.iter().any(|&arg| mentions_self(hir, arg))),
        HirTyKind::Function { params, ret } => {
            params.iter().any(|&param| mentions_self(hir, param))
                || ret.is_some_and(|ret| mentions_self(hir, ret))
        }
        HirTyKind::Error => false,
    }
}

#[cfg(test)]
mod tests {
    use crate::ast::Mutability;
    use crate::hir::{DefId, Hir, HirId, OwnerNode};
    use crate::nameres::PrimTy;
    use crate::testing::lower_to_hir;
    use crate::typeck::results::TypeResolutions;
    use crate::typeck::ty::ctx::TyCtx;
    use crate::typeck::ty::{Ty, TyKind};

    struct Checked {
        hir: Hir,
        tcx: TyCtx,
        types: TypeResolutions,
    }

    fn check(src: &str) -> Checked {
        let hir = lower_to_hir(src);
        crate::testing::clear_diagnostics();

        let checked = crate::typeck::check(crate::testing::session(), &hir);
        Checked {
            hir,
            tcx: checked.tcx,
            types: checked.types,
        }
    }

    fn diagnostics() -> Vec<String> {
        crate::testing::diagnostics()
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect()
    }

    impl Checked {
        fn def(&self, name: &str) -> DefId {
            let root = self.hir.root();
            root.items
                .iter()
                .copied()
                .find(|&id| {
                    let named = match self.hir.def(id) {
                        OwnerNode::Function(f) => f.name,
                        OwnerNode::Struct(s) => s.name,
                        OwnerNode::Enum(e) => e.name,
                        OwnerNode::Trait(t) => t.name,
                        _ => return false,
                    };
                    crate::testing::resolve(named.text) == name
                })
                .unwrap_or_else(|| panic!("no definition named {name:?}"))
        }

        fn impl_block(&self) -> DefId {
            crate::testing::first_impl_block(&self.hir)
        }

        fn def_ty(&self, def: DefId) -> Ty {
            self.types
                .ty_of_def(def)
                .expect("this definition's type was never recorded")
        }

        fn ty(&self, hir_id: HirId) -> Ty {
            self.types
                .ty(hir_id)
                .unwrap_or_else(|| panic!("no type recorded for {hir_id:?}"))
        }

        fn kind(&self, ty: Ty) -> &TyKind {
            self.tcx.kind(ty)
        }

        fn sig(&self, def: DefId) -> (&[Ty], Option<Ty>) {
            let TyKind::Fun { params, ret } = self.kind(self.def_ty(def)) else {
                panic!("a function's type is always a Fun type");
            };
            (params, *ret)
        }

        fn generic(&self, def: DefId, i: usize) -> Ty {
            let generics = match self.hir.def(def) {
                OwnerNode::Struct(s) => &s.generics,
                OwnerNode::Enum(e) => &e.generics,
                OwnerNode::Trait(t) => &t.generics,
                OwnerNode::Function(f) => &f.generics,
                OwnerNode::ImplBlock(e) => &e.impl_generics,
                _ => panic!("this definition declares no generics"),
            };
            self.ty(generics[i])
        }
    }

    #[test]
    fn a_primitive_annotation_lowers_to_its_primitive_type() {
        let checked = check("fun f(x: i32, y: bool) -> i64 { return 0; }");
        let f = checked.def("f");
        let (params, ret) = checked.sig(f);

        assert_eq!(checked.kind(params[0]), &TyKind::Primitive(PrimTy::I32));
        assert_eq!(checked.kind(params[1]), &TyKind::Primitive(PrimTy::Bool));
        assert_eq!(
            checked.kind(ret.expect("f declares a return type")),
            &TyKind::Primitive(PrimTy::I64)
        );
        assert!(diagnostics().is_empty());
    }

    #[test]
    fn a_function_without_a_return_type_has_none() {
        let checked = check("fun f() {}");
        let (params, ret) = checked.sig(checked.def("f"));
        assert!(params.is_empty());
        assert_eq!(ret, None);
    }

    #[test]
    fn an_impl_header_that_mentions_its_own_self_is_a_cycle() {
        let messages = crate::testing::typeck_src(
            "struct Wrap<T> { inner: T }
             impl Wrap<Self> {}",
        );
        assert_eq!(messages, ["`Self` is defined in terms of itself"]);
    }

    #[test]
    fn a_generic_parameter_lowers_to_the_node_that_declares_it() {
        let checked = check("fun identity<T>(x: T) -> T {}");
        let identity = checked.def("identity");
        let (params, ret) = checked.sig(identity);

        assert_eq!(params[0], checked.generic(identity, 0));
        assert_eq!(ret, Some(params[0]));
    }

    #[test]
    fn a_struct_is_itself_applied_to_its_own_parameters() {
        let checked = check("struct Map<K, V> { key: K, value: V }");
        let map = checked.def("Map");
        let (k, v) = (checked.generic(map, 0), checked.generic(map, 1));

        assert_eq!(
            checked.kind(checked.def_ty(map)),
            &TyKind::Adt {
                def: map,
                args: vec![k, v],
            }
        );
        assert!(matches!(checked.kind(k), TyKind::Generic(_)));
        assert_ne!(k, v);
    }

    #[test]
    fn a_field_annotation_naming_a_parameter_lowers_to_that_parameter() {
        let checked = check("struct Wrap<T> { inner: T }");
        let wrap = checked.def("Wrap");
        let struct_ = checked.hir.struct_(wrap);
        let field = checked.ty(struct_.fields[0]);

        assert_eq!(field, checked.generic(wrap, 0));
    }

    #[test]
    fn generic_arguments_are_lowered_positionally() {
        let checked = check(
            "struct Wrap<T> { inner: T }
             fun f(x: Wrap<i32>) {}",
        );
        let wrap = checked.def("Wrap");
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Adt { def, args } = checked.kind(params[0]) else {
            panic!("Wrap<i32> lowers to an Adt");
        };
        assert_eq!(*def, wrap);
        assert_eq!(checked.kind(args[0]), &TyKind::Primitive(PrimTy::I32));
    }

    #[test]
    fn nested_generic_arguments_are_lowered() {
        let checked = check(
            "struct Wrap<T> { inner: T }
             fun f(x: Wrap<Wrap<bool>>) {}",
        );
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Adt { args, .. } = checked.kind(params[0]) else {
            panic!("Wrap<..> lowers to an Adt");
        };
        let TyKind::Adt { args: inner, .. } = checked.kind(args[0]) else {
            panic!("the argument is itself an Adt");
        };
        assert_eq!(checked.kind(inner[0]), &TyKind::Primitive(PrimTy::Bool));
    }

    #[test]
    fn the_wrong_number_of_generic_arguments_is_reported() {
        let checked = check(
            "struct Wrap<T> { inner: T }
             fun f(x: Wrap<i32, bool>) {}",
        );
        let (params, _) = checked.sig(checked.def("f"));

        assert_eq!(checked.kind(params[0]), &TyKind::Error);
        assert_eq!(
            diagnostics(),
            ["this type takes 1 generic argument but 2 were supplied"]
        );
    }

    #[test]
    fn generic_arguments_on_a_type_parameter_are_reported() {
        let checked = check("fun f<T>(x: T<i32>) {}");
        let f = checked.def("f");
        let (params, _) = checked.sig(f);

        assert_eq!(params[0], checked.generic(f, 0));
        assert_eq!(
            diagnostics(),
            ["a generic type parameter takes no generic arguments"]
        );
    }

    #[test]
    fn compound_annotations_lower_structurally() {
        let checked = check("fun f(a: &i32, b: (i32, bool), c: [bool; 4], d: any i32) {}");
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Ref { base, mutability } = checked.kind(params[0]) else {
            panic!("&i32 lowers to a Ref");
        };
        assert_eq!(*mutability, Mutability::Immutable);
        assert_eq!(checked.kind(*base), &TyKind::Primitive(PrimTy::I32));

        let TyKind::Tuple(elems) = checked.kind(params[1]) else {
            panic!("(i32, bool) lowers to a Tuple");
        };
        assert_eq!(checked.kind(elems[0]), &TyKind::Primitive(PrimTy::I32));
        assert_eq!(checked.kind(elems[1]), &TyKind::Primitive(PrimTy::Bool));

        let TyKind::Array { elem, len } = checked.kind(params[2]) else {
            panic!("[bool; 4] lowers to an Array");
        };
        assert_eq!(checked.kind(*elem), &TyKind::Primitive(PrimTy::Bool));
        assert!(
            len.is_some(),
            "the length expression is addressed, not dropped"
        );

        let TyKind::Any(base) = checked.kind(params[3]) else {
            panic!("any i32 lowers to an Any");
        };
        assert_eq!(checked.kind(*base), &TyKind::Primitive(PrimTy::I32));
    }

    #[test]
    fn array_len_rejects_a_non_usize_suffix() {
        check("fun f(a: [i32; 4_i32]) {}");
        assert_eq!(
            diagnostics(),
            ["mismatched types: expected `usize`, found `i32`"]
        );
    }

    #[test]
    fn an_array_length_literal_is_folded_into_the_type() {
        let checked = check("fun f(a: [i32; 4]) {}");
        let (params, _) = checked.sig(checked.def("f"));

        assert!(matches!(
            checked.kind(params[0]),
            TyKind::Array { len: Some(4), .. }
        ));
        assert_eq!(diagnostics(), Vec::<String>::new());
    }

    #[test]
    fn an_array_length_with_digit_separators_is_folded() {
        let checked = check("fun f(a: [i32; 1_0]) {}");
        let (params, _) = checked.sig(checked.def("f"));

        assert!(matches!(
            checked.kind(params[0]),
            TyKind::Array { len: Some(10), .. }
        ));
        assert_eq!(diagnostics(), Vec::<String>::new());
    }

    #[test]
    fn two_arrays_of_the_same_length_are_the_same_type() {
        let checked = check("fun f(a: [i32; 4], b: [i32; 2 * 2]) {}");
        let (params, _) = checked.sig(checked.def("f"));

        assert_eq!(params[0], params[1]);
        assert_eq!(diagnostics(), Vec::<String>::new());
    }

    #[test]
    fn an_array_length_is_folded_through_arithmetic() {
        for (src, expected) in [
            ("fun f(a: [i32; 2 * 4]) {}", 8),
            ("fun f(a: [i32; 8 - 1]) {}", 7),
            ("fun f(a: [i32; 3 + 4 * 2]) {}", 11),
            ("fun f(a: [i32; 9 / 3]) {}", 3),
            ("fun f(a: [i32; 9 % 4]) {}", 1),
        ] {
            let checked = check(src);
            let (params, _) = checked.sig(checked.def("f"));
            let TyKind::Array { len: Some(len), .. } = checked.kind(params[0]) else {
                panic!("{src} lowers to a sized array");
            };
            assert_eq!(*len, expected, "for {src}");
            assert_eq!(diagnostics(), Vec::<String>::new(), "for {src}");
        }
    }

    #[test]
    fn an_array_length_that_is_not_a_constant_is_rejected() {
        check("fun f(n: usize, a: [i32; n]) {}");
        assert_eq!(diagnostics(), ["array length must be a constant"]);
    }

    #[test]
    fn an_array_length_that_calls_a_function_is_rejected() {
        check("fun len() -> usize { return 4; } fun f(a: [i32; len()]) {}");
        assert_eq!(diagnostics(), ["array length must be a constant"]);
    }

    #[test]
    fn a_negative_array_length_is_rejected() {
        check("fun f(a: [i32; 3 - 8]) {}");
        assert_eq!(diagnostics(), ["array length cannot be negative"]);
    }

    #[test]
    fn an_array_length_dividing_by_zero_is_rejected() {
        check("fun f(a: [i32; 4 / 0]) {}");
        assert_eq!(diagnostics(), ["array length divides by zero"]);
    }

    #[test]
    fn an_array_length_that_overflows_is_rejected() {
        check("fun f(a: [i32; 170141183460469231731687303715884105727 * 2]) {}");
        assert_eq!(
            diagnostics(),
            ["array length overflowed while being evaluated"]
        );
    }

    #[test]
    fn a_rejected_array_length_poisons_the_array_type() {
        let checked = check("fun f(n: usize, a: [i32; n]) {}");
        let (params, _) = checked.sig(checked.def("f"));

        assert_eq!(checked.kind(params[1]), &TyKind::Error);
    }

    #[test]
    fn iso_lowers_structurally() {
        let checked = check("fun f(a: iso i32) {}");
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Iso(base) = checked.kind(params[0]) else {
            panic!("iso i32 lowers to an Iso");
        };
        assert_eq!(checked.kind(*base), &TyKind::Primitive(PrimTy::I32));
    }

    #[test]
    fn a_bare_trait_used_as_a_type_is_rejected() {
        let checked = check(
            "trait Show { fun show(&self); }
             fun f(x: Show) {}",
        );
        let (params, _) = checked.sig(checked.def("f"));

        assert_eq!(checked.kind(params[0]), &TyKind::Error);
        assert_eq!(
            diagnostics(),
            ["a trait cannot be used as a type on its own"]
        );
    }

    #[test]
    fn a_bare_trait_is_rejected_in_a_field_even_when_applied_to_arguments() {
        let checked = check(
            "trait Index<K, V> { fun index(&self, key: K) -> &V; }
             struct Wrap { inner: Index<i32, bool> }",
        );
        let wrap = checked.def("Wrap");
        let struct_ = checked.hir.struct_(wrap);
        let field = checked.ty(struct_.fields[0]);

        assert_eq!(checked.kind(field), &TyKind::Error);
        assert_eq!(
            diagnostics(),
            ["a trait cannot be used as a type on its own"]
        );
    }

    #[test]
    fn dyn_lowers_to_the_trait_it_names() {
        let checked = check(
            "trait Show { fun show(&self); }
             fun f(x: &dyn Show) {}",
        );
        let show = checked.def("Show");
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Ref { base, .. } = checked.kind(params[0]) else {
            panic!("&dyn Show lowers to a Ref");
        };
        assert_eq!(
            checked.kind(*base),
            &TyKind::Dyn {
                trait_: show,
                args: Vec::new(),
            }
        );
    }

    #[test]
    fn dyn_carries_the_traits_generic_arguments() {
        let checked = check(
            "trait Index<K, V> { fun index(&self, key: K) -> &V; }
             fun f(x: &dyn Index<i32, bool>) {}",
        );
        let index = checked.def("Index");
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Ref { base, .. } = checked.kind(params[0]) else {
            panic!("&dyn Index<i32, bool> lowers to a Ref");
        };
        let TyKind::Dyn { trait_, args } = checked.kind(*base) else {
            panic!("dyn Index<i32, bool> lowers to a Dyn");
        };
        assert_eq!(*trait_, index);
        assert_eq!(
            args.iter()
                .map(|&arg| checked.kind(arg))
                .collect::<Vec<_>>(),
            [
                &TyKind::Primitive(PrimTy::I32),
                &TyKind::Primitive(PrimTy::Bool)
            ]
        );
    }

    #[test]
    fn dyn_checks_the_traits_argument_count() {
        let checked = check(
            "trait Index<K, V> { fun index(&self, key: K) -> &V; }
             fun f(x: &dyn Index<i32>) {}",
        );
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Ref { base, .. } = checked.kind(params[0]) else {
            panic!("&dyn Index<i32> lowers to a Ref");
        };
        assert_eq!(checked.kind(*base), &TyKind::Error);
        assert_eq!(
            crate::testing::diagnostics()
                .into_iter()
                .map(|diagnostic| diagnostic.message)
                .collect::<Vec<_>>(),
            ["`Index` takes 2 generic arguments but 1 was supplied"]
        );
    }

    #[test]
    fn self_inside_a_struct_is_the_struct_applied_to_its_parameters() {
        let checked = check("struct Wrap<T> { inner: Self }");
        let wrap = checked.def("Wrap");
        let struct_ = checked.hir.struct_(wrap);
        let field = checked.ty(struct_.fields[0]);

        assert_eq!(field, checked.def_ty(wrap));
        assert_eq!(
            checked.kind(field),
            &TyKind::Adt {
                def: wrap,
                args: vec![checked.generic(wrap, 0)],
            }
        );
    }

    #[test]
    fn self_inside_a_trait_stays_the_traits_own_parameter() {
        let checked = check("trait Show { fun clone(&self) -> Self; }");
        let show = checked.def("Show");

        assert_eq!(checked.kind(checked.def_ty(show)), &TyKind::SelfTy(show));
    }

    #[test]
    fn self_inside_an_impl_is_the_type_being_implemented() {
        let checked = check(
            "struct Wrap<T> { inner: T }
             impl<T> Wrap<T> { fun get(&self) -> Self {} }",
        );
        let wrap = checked.def("Wrap");
        let impl_def = checked.impl_block();

        assert_eq!(
            checked.kind(checked.def_ty(impl_def)),
            &TyKind::Adt {
                def: wrap,
                args: vec![checked.generic(impl_def, 0)],
            }
        );
    }

    #[test]
    fn a_primitive_impl_blocks_self_ty_is_the_primitive() {
        let checked = check("impl i32 { fun get(&self) -> Self {} }");
        let impl_def = checked.impl_block();

        assert_eq!(
            checked.kind(checked.def_ty(impl_def)),
            &TyKind::Primitive(PrimTy::I32)
        );
    }

    #[test]
    fn an_impl_blocks_parameters_are_distinct_from_the_structs_own() {
        let checked = check(
            "struct Wrap<T> { inner: T }
             impl<T> Wrap<T> { fun get(&self) -> Self {} }",
        );
        assert_ne!(
            checked.generic(checked.def("Wrap"), 0),
            checked.generic(checked.impl_block(), 0)
        );
    }

    #[test]
    fn a_method_takes_self_as_its_first_parameter() {
        let checked = check(
            "struct Wrap<T> { inner: T }
             impl<T> Wrap<T> { fun get(&self, other: i32) -> Self {} }",
        );
        let impl_def = checked.impl_block();
        let block = checked.hir.impl_block(impl_def);
        let (params, ret) = checked.sig(block.methods[0]);

        assert_eq!(params.len(), 2, "`self` counts as a parameter");
        let TyKind::Ref { base, mutability } = checked.kind(params[0]) else {
            panic!("&self lowers to a Ref");
        };
        assert_eq!(*mutability, Mutability::Immutable);
        assert_eq!(*base, checked.def_ty(impl_def));
        assert_eq!(checked.kind(params[1]), &TyKind::Primitive(PrimTy::I32));
        assert_eq!(ret, Some(checked.def_ty(impl_def)));
    }

    #[test]
    fn structurally_equal_annotations_share_one_handle() {
        let checked = check("fun f(a: (i32, bool), b: (i32, bool)) {}");
        let (params, _) = checked.sig(checked.def("f"));
        assert_eq!(params[0], params[1]);
    }

    #[test]
    fn a_function_type_is_usable_as_a_parameter_annotation() {
        let checked = check("fun f(callback: fun(i32) -> bool) {}");
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Fun { params: inner, ret } = checked.kind(params[0]) else {
            panic!("fun(i32) -> bool lowers to a Fun type");
        };
        assert_eq!(checked.kind(inner[0]), &TyKind::Primitive(PrimTy::I32));
        assert_eq!(
            ret.map(|r| checked.kind(r).clone()),
            Some(TyKind::Primitive(PrimTy::Bool))
        );
    }

    #[test]
    fn a_tuple_of_function_types_lowers_elementwise() {
        let checked = check("fun f(x: (fun() -> i32, fun() -> bool)) {}");
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Tuple(elems) = checked.kind(params[0]) else {
            panic!("expected a tuple type");
        };
        assert!(matches!(checked.kind(elems[0]), TyKind::Fun { .. }));
        assert!(matches!(checked.kind(elems[1]), TyKind::Fun { .. }));
    }

    #[test]
    fn an_array_of_tuples_and_a_tuple_of_arrays_both_lower() {
        let checked = check("fun f(a: [(i32, bool); 3], b: ([i32; 2], [bool; 2])) {}");
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Array { elem, .. } = checked.kind(params[0]) else {
            panic!("expected an array type");
        };
        assert!(matches!(checked.kind(*elem), TyKind::Tuple(_)));

        let TyKind::Tuple(elems) = checked.kind(params[1]) else {
            panic!("expected a tuple type");
        };
        assert!(matches!(checked.kind(elems[0]), TyKind::Array { .. }));
        assert!(matches!(checked.kind(elems[1]), TyKind::Array { .. }));
    }

    #[test]
    fn generic_arguments_nest_three_levels_deep() {
        let checked = check(
            "struct Wrap<T> { inner: T }
             fun f(x: Wrap<Wrap<Wrap<i32>>>) {}",
        );
        let (params, _) = checked.sig(checked.def("f"));

        let TyKind::Adt { args: l1, .. } = checked.kind(params[0]) else {
            panic!("expected an Adt");
        };
        let TyKind::Adt { args: l2, .. } = checked.kind(l1[0]) else {
            panic!("expected a nested Adt");
        };
        let TyKind::Adt { args: l3, .. } = checked.kind(l2[0]) else {
            panic!("expected a doubly nested Adt");
        };
        assert_eq!(checked.kind(l3[0]), &TyKind::Primitive(PrimTy::I32));
    }

    #[test]
    fn a_generic_field_may_be_a_function_type_over_the_structs_own_parameter() {
        let checked = check("struct Container<T> { f: fun(T) -> T }");
        let container = checked.def("Container");
        let struct_ = checked.hir.struct_(container);
        let field = checked.ty(struct_.fields[0]);

        let TyKind::Fun { params, ret } = checked.kind(field) else {
            panic!("fun(T) -> T lowers to a Fun type");
        };
        let t = checked.generic(container, 0);
        assert_eq!(params[0], t);
        assert_eq!(*ret, Some(t));
    }

    #[test]
    fn self_may_appear_nested_inside_a_tuple_field() {
        let checked = check("struct Wrap<T> { pair: (Self, i32) }");
        let wrap = checked.def("Wrap");
        let struct_ = checked.hir.struct_(wrap);
        let field = checked.ty(struct_.fields[0]);

        let TyKind::Tuple(elems) = checked.kind(field) else {
            panic!("(Self, i32) lowers to a Tuple");
        };
        assert_eq!(elems[0], checked.def_ty(wrap));
    }

    #[test]
    fn a_traits_own_generic_and_self_both_appear_across_its_methods() {
        let checked = check(
            "trait Container<T> {
                 fun get(&self) -> T;
                 fun replace(&mut self, v: T) -> Self;
             }",
        );
        let container = checked.def("Container");
        let trait_ = checked.hir.trait_(container);

        let get_sig = checked.sig(trait_.functions[0]);
        assert_eq!(get_sig.1, Some(checked.generic(container, 0)));

        let (replace_params, replace_ret) = checked.sig(trait_.functions[1]);
        assert_eq!(replace_params[1], checked.generic(container, 0));
        assert_eq!(replace_ret, Some(checked.def_ty(container)));
    }
    #[test]
    fn a_qualified_projection_on_a_concrete_type_resolves_to_its_definition() {
        let checked = check(
            "trait Container { type Item; fun get(&self) -> Self::Item; }
             struct Number { value: i32 }
             impl Number with Container {
                 type Item = i32;
                 fun get(&self) -> i32 { return self.value; }
             }
             fun f(x: <Number as Container>::Item) {}",
        );
        let (params, _) = checked.sig(checked.def("f"));

        assert_eq!(checked.kind(params[0]), &TyKind::Primitive(PrimTy::I32));
        assert!(diagnostics().is_empty());
    }

    #[test]
    fn a_qualified_projection_on_a_parameter_uses_the_traits_associated_parameter() {
        let checked = check(
            "trait Container { type Item; fun get(&self) -> Self::Item; }
             fun f<T: Container>(x: T) -> <T as Container>::Item { return x.get(); }",
        );
        let _ = checked.sig(checked.def("f"));

        assert!(diagnostics().is_empty());
    }

    #[test]
    fn impl_trait_is_only_allowed_in_return_position() {
        let messages =
            crate::testing::typeck_src("trait Show { fun show(&self); } fun f(x: impl Show) {}");
        assert_eq!(
            messages,
            ["`impl Trait` is only allowed in return position"]
        );
    }

    #[test]
    fn a_return_position_impl_trait_checks_the_returned_type() {
        crate::testing::typeck_accepts(
            "trait Show { fun show(&self); }
             struct Foo {}
             impl Foo with Show { fun show(&self) {} }
             fun make() -> impl Show { return Foo {}; }
             fun f() { let x = make(); x.show(); }",
        );
    }

    #[test]
    fn a_return_position_impl_trait_requires_the_bound() {
        crate::testing::typeck_rejects(
            "trait Show { fun show(&self); }
             struct Bare {}
             fun make() -> impl Show { return Bare {}; }",
            "the trait bound",
        );
    }

    #[test]
    fn an_unknown_associated_type_on_a_trait_is_reported() {
        let messages = crate::testing::typeck_src("trait T { fun f(&self) -> Self::Missing; }");
        assert!(
            messages
                .iter()
                .any(|m| m.contains("`Missing` is not an associated type of this trait")),
            "{messages:?}"
        );
    }

    #[test]
    fn an_explicit_associated_type_definition_lowers_at_the_use_site() {
        let messages = crate::testing::typeck_src(
            "trait T { type Item; fun get(&self) -> Self::Item; }
             struct S { value: i32 }
             impl S with T {
                 type Item = i32;
                 fun get(&self) -> Self::Item { return self.value; }
             }",
        );
        assert!(messages.is_empty(), "{messages:?}");
    }

    #[test]
    fn a_trait_default_associated_type_lowers_at_the_use_site() {
        let messages = crate::testing::typeck_src(
            "trait T { type Item = i32; fun get(&self) -> Self::Item; }
             struct S { value: i32 }
             impl S with T {
                 fun get(&self) -> Self::Item { return self.value; }
             }",
        );
        assert!(messages.is_empty(), "{messages:?}");
    }

    #[test]
    fn an_unknown_associated_type_on_an_impl_is_reported() {
        let messages = crate::testing::typeck_src(
            "trait T { type Item = i32; }
             struct S { }
             impl S with T {
                 fun get(&self) -> Self::Missing { return 0; }
             }",
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("`Missing` is not an associated type of this trait")),
            "{messages:?}"
        );
    }

    #[test]
    fn self_outside_a_type_definition_is_unavailable() {
        let messages = crate::testing::typeck_src("fun f(x: Self) {}");
        assert!(
            messages.iter().any(|m| m == "`Self` is not available here"),
            "{messages:?}"
        );
    }

    #[test]
    fn an_array_length_literal_too_large_for_the_folder_is_reported() {
        let messages = crate::testing::typeck_src(
            "fun f(x: [i32; 999999999999999999999999999999999999999999999999]) {}",
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("array length overflowed")),
            "{messages:?}"
        );
    }

    #[test]
    fn a_negative_array_length_is_reported_after_folding() {
        let messages = crate::testing::typeck_src("fun f(x: [i32; -1]) {}");
        assert!(
            messages
                .iter()
                .any(|m| m.contains("array length cannot be negative")),
            "{messages:?}"
        );
    }
}
