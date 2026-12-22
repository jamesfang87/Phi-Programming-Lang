use crate::ast::{BinaryOp, Ident, Literal, Mutability, UnaryOp};
use crate::driver::source::SrcSpan;
use crate::hir::{AccessArgs, ExprId, ExprKind, HirId, Local as HirLocal, Payload, Res};
use crate::mir::lower::ctx::BodyLowerCtx;
use crate::mir::{
    AggregateKind, AssertMessage, CastKind, ConstKind, Constant, Operand, Place, Projection,
    Rvalue, StatementKind, TerminatorKind,
};
use crate::nameres::PrimTy;
use crate::session::Session;
use crate::typeck::results::DerefMode;
use crate::typeck::ty::ctx::TyCtx;
use crate::typeck::ty::{Ty, TyKind};

impl<'a> BodyLowerCtx<'a> {
    pub(crate) fn lower_operand(&mut self, expr_id: impl Into<HirId>) -> Operand {
        let expr_id = expr_id.into();
        if let Some(target) = self.take_unsize_target(expr_id) {
            return self.lower_coerced_operand(expr_id, target);
        }
        self.lower_operand_without_coercion(expr_id)
    }

    fn take_unsize_target(&mut self, expr_id: impl Into<HirId>) -> Option<Ty> {
        let expr_id = expr_id.into();
        if self.is_coerced(expr_id) {
            return None;
        }
        let target = self.types.unsize(expr_id)?;
        self.mark_coerced(expr_id);
        Some(target)
    }

    fn lower_coerced_operand(&mut self, expr_id: impl Into<HirId>, target: Ty) -> Operand {
        let expr_id = expr_id.into();
        let span = self.hir.expr(expr_id).span;
        let inner = self.lower_operand_without_coercion(expr_id);

        let target_kind = self.tcx.kind(target).clone();
        if matches!(target_kind, TyKind::Primitive(PrimTy::Str)) {
            return inner;
        }

        let base = match target_kind {
            TyKind::Ref { base, .. } | TyKind::Iso(base) => base,
            other => unreachable!(
                "mir::lower: a recorded unsize target is always a reference, `iso`, or `str`, \
                 found {other:?}"
            ),
        };

        let rvalue = match self.tcx.kind(base).clone() {
            TyKind::Dyn { trait_, .. } => Rvalue::Unsize {
                operand: inner,
                trait_,
            },
            TyKind::Array { len: None, .. } => Rvalue::Cast {
                operand: inner,
                ty: target,
                kind: CastKind::UnsizeSlice,
            },
            other => unreachable!(
                "mir::lower: a recorded unsize target refers to {other:?}, which has no unsizing"
            ),
        };
        let temp = self.new_temp(target, span);
        self.assign(Place::from_local(temp), rvalue, span);
        Operand::Move(Place::from_local(temp))
    }

    fn lower_operand_without_coercion(&mut self, expr_id: impl Into<HirId>) -> Operand {
        let expr_id = expr_id.into();
        let expr_kind_is_trivial = matches!(
            self.hir.expr(expr_id).kind,
            ExprKind::Literal(_) | ExprKind::Path(_)
        );
        if !expr_kind_is_trivial {
            let ty = self.expr_ty(expr_id);
            let span = self.hir.expr(expr_id).span;
            let temp = self.new_temp(ty, span);
            let dest = Place::from_local(temp);
            self.lower_expr_into(expr_id, dest.clone());
            return self.operand_for_place(dest, ty);
        }

        let ty = self.expr_ty(expr_id);
        let span = self.hir.expr(expr_id).span;
        match self.hir.expr(expr_id).kind.clone() {
            ExprKind::Literal(lit) => Operand::Constant(self.lower_literal(lit, ty)),
            ExprKind::Path(path) => match path.res {
                Res::Local(local) => {
                    let place = self.place_for(hir_local_id(local));
                    self.operand_for_place(place, ty)
                }
                Res::Function(def) => {
                    let args = self.call_type_args(expr_id);
                    self.reify_fn_pointer(def, args, ty, span)
                }
                other => unreachable!("mir::lower: a value-position path resolves to {other:?}"),
            },
            _ => unreachable!("handled by the fast-path check above"),
        }
    }

    pub(crate) fn lower_place(&mut self, expr_id: impl Into<HirId>) -> Place {
        let expr_id = expr_id.into();
        let expr = self.hir.expr(expr_id);
        let span = expr.span;
        match expr.kind.clone() {
            ExprKind::Path(path) => match path.res {
                Res::Local(local) => self.place_for(hir_local_id(local)),
                other => unreachable!("mir::lower: a place-position path resolves to {other:?}"),
            },
            ExprKind::Access {
                base,
                member,
                args: crate::hir::AccessArgs::None,
            } => self.lower_field_place(base, member),
            ExprKind::Index { base, index } => self.lower_index_place(expr_id, base, index, span),
            ExprKind::Unary {
                op: UnaryOp::Deref,
                operand,
            } => self.lower_deref_place(operand),
            ExprKind::Unary {
                op: UnaryOp::Not, ..
            } => unreachable!("`!` is never a place"),
            _ => {
                let ty = self.expr_ty(expr_id);
                let temp = self.new_temp(ty, span);
                let dest = Place::from_local(temp);
                self.lower_expr_into(expr_id, dest.clone());
                dest
            }
        }
    }

    pub(crate) fn lower_expr_discarding(&mut self, expr_id: impl Into<HirId>) {
        let expr_id = expr_id.into();
        let expr = self.hir.expr(expr_id);
        let span = expr.span;
        match expr.kind.clone() {
            ExprKind::Path(_) | ExprKind::Access { .. } | ExprKind::Index { .. } => {
                let place = self.lower_place(expr_id);
                self.push_stmt(StatementKind::PlaceMention(place), span);
            }
            ExprKind::Literal(_) => {}
            ExprKind::Assign { lhs, rhs } => {
                self.lower_assign_effect(expr_id, lhs, rhs, span);
            }
            ExprKind::AssignOp { op, lhs, rhs } => {
                self.lower_assign_op_effect(expr_id, op, lhs, rhs, span);
            }
            _ => {
                let ty = self.expr_ty(expr_id);
                let temp = self.new_temp(ty, span);
                self.lower_expr_into(expr_id, Place::from_local(temp));
            }
        }
    }

    fn lower_assign_effect(&mut self, expr_id: HirId, lhs: ExprId, rhs: ExprId, span: SrcSpan) {
        if self.lower_index_set_assign(expr_id, lhs, rhs, span) {
            return;
        }
        let place = self.lower_place(lhs);
        self.lower_expr_into(rhs, place);
    }

    fn lower_assign_op_effect(
        &mut self,
        expr_id: HirId,
        op: BinaryOp,
        lhs: impl Into<HirId>,
        rhs: impl Into<HirId>,
        span: SrcSpan,
    ) {
        let (lhs, rhs) = (lhs.into(), rhs.into());
        let place = self.lower_write_place(lhs);
        let lhs_ty = self.expr_ty(lhs);
        let result_local = self.new_temp(lhs_ty, span);
        let result = Place::from_local(result_local);

        if self.types.call(expr_id).is_some() {
            self.lower_operator_call_into(
                expr_id,
                lhs.into(),
                vec![rhs.into()],
                result.clone(),
                span,
            );
        } else {
            let lhs_operand = self.operand_for_place(place.clone(), lhs_ty);
            let rhs_operand = self.lower_operand(rhs);
            self.lower_binary_op_into(op, lhs_operand, rhs_operand, result.clone(), lhs_ty, span);
        }

        self.assign(place, Rvalue::Use(Operand::Move(result)), span);
    }

    pub(crate) fn lower_expr_into(&mut self, expr_id: impl Into<HirId>, dest: Place) {
        let expr_id = expr_id.into();
        let expr = self.hir.expr(expr_id);
        let span = expr.span;
        let ty = self.expr_ty(expr_id);

        if let Some(target) = self.take_unsize_target(expr_id) {
            let operand = self.lower_coerced_operand(expr_id, target);
            self.assign(dest, Rvalue::Use(operand), span);
            return;
        }

        match expr.kind.clone() {
            ExprKind::Literal(_) | ExprKind::Path(_) => {
                let operand = self.lower_operand(expr_id);
                self.assign(dest, Rvalue::Use(operand), span);
            }
            ExprKind::Unary { op, operand } => {
                self.lower_unary_into(expr_id, op, operand, dest, span)
            }
            ExprKind::Binary { op, lhs, rhs } => {
                self.lower_binary_into(expr_id, op, lhs, rhs, dest, span)
            }
            ExprKind::Assign { lhs, rhs } => self.lower_assign_into(expr_id, lhs, rhs, dest, span),
            ExprKind::AssignOp { op, lhs, rhs } => {
                self.lower_assign_op_into(expr_id, op, lhs, rhs, dest, span)
            }
            ExprKind::Borrow {
                mutability,
                operand,
            } => self.lower_borrow_into(mutability, operand, dest, span),
            ExprKind::Call { .. } => {
                let mode = any_mode_of_ty(self.tcx, ty);
                self.lower_call_like_into(expr_id, dest, mode, span);
            }

            ExprKind::Access { base, member, args } if self.hir.names_a_type(base.into()) => {
                let payload = variant_payload_of(&args);
                self.lower_variant_into(member, ty, &payload, dest, span);
            }
            ExprKind::Access {
                args: crate::hir::AccessArgs::Call(_),
                ..
            } => {
                let mode = any_mode_of_ty(self.tcx, ty);
                self.lower_call_like_into(expr_id, dest, mode, span);
            }

            ExprKind::Access {
                args: crate::hir::AccessArgs::Record(_),
                ..
            } => unreachable!("a record payload only ever builds a variant, handled above"),
            ExprKind::Access {
                args: crate::hir::AccessArgs::None,
                ..
            } => self.lower_access_none_into(expr_id, dest, ty, span),
            ExprKind::Index { .. } => self.lower_index_into(expr_id, dest, ty, span),
            ExprKind::Ctor { payload, .. } => {
                self.lower_ctor_into(ty, &payload, dest, span);
            }
            ExprKind::Variant { variant, payload } => {
                self.lower_variant_into(variant, ty, &payload, dest, span);
            }
            ExprKind::Tuple(elems) => self.lower_tuple_into(&elems, dest, span),
            ExprKind::Try(inner) => self.lower_try_into(inner, ty, dest, span),
            ExprKind::If {
                cond,
                then_block,
                else_block,
            } => self.lower_if_into(cond, then_block, else_block, dest, span),
            ExprKind::Match { scrutinee, arms } => self.lower_match_into(scrutinee, &arms, dest),
            ExprKind::Loop { label, block, .. } => {
                self.lower_loop_into(block, label.map(|label| label.text), dest, span)
            }
            ExprKind::Block(block) => self.lower_block(block, Some(dest)),
            ExprKind::Closure(def_id) => self.lower_closure_literal_into(def_id, dest, span),
            ExprKind::Cast { expr, .. } => self.lower_cast_into(expr, ty, dest, span),
            ExprKind::New(operand) => self.lower_new_into(operand, dest, span),
            ExprKind::NewArray { elem, count } => {
                self.lower_new_array_into(elem, count, dest, span)
            }

            ExprKind::Spawn(_) => panic!(
                "mir::lower: `spawn` is not yet implemented (the runtime nursery API is illustrative only)"
            ),

            ExprKind::Concurrent(_) => panic!(
                "mir::lower: `concurrent` is not yet implemented (the runtime nursery API is illustrative only)"
            ),
            ExprKind::Assert { cond, msg } => {
                self.lower_trap_into(Some(cond), msg, AssertMessage::Assert, dest, span);
            }
            ExprKind::Panic { msg } => {
                self.lower_trap_into(None::<HirId>, msg, AssertMessage::Panic, dest, span);
            }
            ExprKind::Unreachable { msg } => {
                self.lower_trap_into(None::<HirId>, msg, AssertMessage::Unreachable, dest, span);
            }
            ExprKind::Error => {
                unreachable!("a fully type-checked body contains no ExprKind::Error")
            }
        }
    }

    fn lower_unary_into(
        &mut self,
        expr_id: HirId,
        op: UnaryOp,
        operand: ExprId,
        dest: Place,
        span: SrcSpan,
    ) {
        if op == UnaryOp::Deref {
            let place = self.lower_deref_place(operand);
            let operand = match self.types.deref_mode(expr_id) {
                DerefMode::Copy => Operand::Copy(place),
                DerefMode::Move => Operand::Move(place),
            };
            self.assign(dest, Rvalue::Use(operand), span);
            return;
        }

        if self.types.call(expr_id).is_some() {
            self.lower_operator_call_into(expr_id, operand, Vec::new(), dest, span);
            return;
        }

        let operand_ty = self.expr_ty(operand);
        let int_operand = matches!(
            self.tcx.kind(operand_ty),
            TyKind::Primitive(prim) if prim.is_integer()
        );
        let literal = matches!(self.hir.expr(operand).kind, ExprKind::Literal(_));
        if op == UnaryOp::Neg
            && int_operand
            && !literal
            && self.mode == crate::driver::cli::Mode::Debug
        {
            let zero = Operand::Constant(Constant {
                ty: operand_ty,
                kind: ConstKind::Int(0),
            });
            let operand = self.lower_operand(operand);
            self.lower_binary_op_into(BinaryOp::Sub, zero, operand, dest, operand_ty, span);
        } else {
            let operand = self.lower_operand(operand);
            self.assign(dest, Rvalue::UnaryOp(op, operand), span);
        }
    }

    fn lower_assign_into(
        &mut self,
        expr_id: HirId,
        lhs: ExprId,
        rhs: ExprId,
        dest: Place,
        span: SrcSpan,
    ) {
        if !self.lower_index_set_assign(expr_id, lhs, rhs, span) {
            let place = self.lower_place(lhs);
            self.lower_expr_into(rhs, place);
        }
        self.assign_unit(dest, span);
    }

    fn lower_assign_op_into(
        &mut self,
        expr_id: HirId,
        op: BinaryOp,
        lhs: ExprId,
        rhs: ExprId,
        dest: Place,
        span: SrcSpan,
    ) {
        let place = self.lower_write_place(lhs);
        let lhs_ty = self.expr_ty(lhs);
        let result_local = self.new_temp(lhs_ty, span);
        let result = Place::from_local(result_local);

        if self.types.call(expr_id).is_some() {
            self.lower_operator_call_into(expr_id, lhs, vec![rhs], result.clone(), span);
        } else {
            let lhs_operand = self.operand_for_place(place.clone(), lhs_ty);
            let rhs_operand = self.lower_operand(rhs);
            self.lower_binary_op_into(op, lhs_operand, rhs_operand, result.clone(), lhs_ty, span);
        }

        self.assign(place, Rvalue::Use(Operand::Move(result)), span);
        self.assign_unit(dest, span);
    }

    fn lower_borrow_into(
        &mut self,
        mutability: Mutability,
        operand: ExprId,
        dest: Place,
        span: SrcSpan,
    ) {
        if self.is_any_specialized_call(operand) {
            let mode = if mutability == Mutability::Mutable {
                crate::mir::AnyMode::RefMut
            } else {
                crate::mir::AnyMode::Ref
            };
            self.lower_call_like_into(operand, dest, mode, span);
        } else {
            if self.is_overloaded_index(operand) {
                self.lower_call_like_into(operand, dest, crate::mir::AnyMode::Owned, span);
                return;
            }
            let place = self.lower_place(operand);
            self.assign(dest, Rvalue::Ref { mutability, place }, span);
        }
    }

    fn lower_access_none_into(&mut self, expr_id: HirId, dest: Place, ty: Ty, span: SrcSpan) {
        let place = self.lower_place(expr_id);
        let operand = self.operand_for_place(place, ty);
        self.assign(dest, Rvalue::Use(operand), span);
    }

    fn lower_index_into(&mut self, expr_id: HirId, dest: Place, ty: Ty, span: SrcSpan) {
        if self.types.call(expr_id).is_some() {
            self.lower_call_like_into(expr_id, dest, crate::mir::AnyMode::Owned, span);
        } else {
            let place = self.lower_place(expr_id);
            let operand = self.operand_for_place(place, ty);
            self.assign(dest, Rvalue::Use(operand), span);
        }
    }

    fn lower_tuple_into(&mut self, elems: &[ExprId], dest: Place, span: SrcSpan) {
        let operands = elems.iter().map(|&elem| self.lower_operand(elem)).collect();
        self.assign(
            dest,
            Rvalue::Aggregate(Box::new(AggregateKind::Tuple), operands),
            span,
        );
    }

    fn lower_cast_into(&mut self, operand: ExprId, ty: Ty, dest: Place, span: SrcSpan) {
        let operand = self.lower_operand(operand);
        self.assign(
            dest,
            Rvalue::Cast {
                operand,
                ty,
                kind: CastKind::Primitive,
            },
            span,
        );
    }

    fn lower_new_into(&mut self, operand: ExprId, dest: Place, span: SrcSpan) {
        let operand = self.lower_operand(operand);
        self.assign(dest, Rvalue::New(operand), span);
    }

    fn lower_new_array_into(&mut self, elem: ExprId, count: ExprId, dest: Place, span: SrcSpan) {
        let elem = self.lower_operand(elem);
        let count = self.lower_operand(count);
        self.assign(dest, Rvalue::NewArray { elem, count }, span);
    }

    fn lower_trap_into(
        &mut self,
        cond: Option<impl Into<HirId>>,
        msg: Option<impl Into<HirId>>,
        build_assert_message: fn(Option<Operand>) -> AssertMessage,
        dest: Place,
        span: SrcSpan,
    ) {
        let (cond, msg) = (cond.map(Into::into), msg.map(Into::into));
        let msg_operand = msg.map(|m| self.lower_operand(m));
        let (cond_operand, expected) = match cond {
            Some(cond) => (self.lower_operand(cond), true),
            None => {
                let bool_ty = self.tcx.mk_prim(PrimTy::Bool);
                let operand = Operand::Constant(Constant {
                    ty: bool_ty,
                    kind: ConstKind::Bool(true),
                });
                (operand, false)
            }
        };
        let target = self.new_block();
        self.set_terminator(
            TerminatorKind::Assert {
                cond: cond_operand,
                expected,
                msg: build_assert_message(msg_operand),
                target,
            },
            span,
        );
        self.switch_to(target);
        if cond.is_some() {
            self.assign_unit(dest, span);
        }
    }

    pub(crate) fn expr_ty(&mut self, expr_id: impl Into<HirId>) -> Ty {
        let expr_id = expr_id.into();
        let ty = self
            .types
            .ty(expr_id)
            .unwrap_or_else(|| panic!("mir::lower: {expr_id:?} has no recorded type"));
        self.resolve_any(ty, self.any_mode)
    }

    pub(crate) fn assign(&mut self, dest: Place, rvalue: Rvalue, span: SrcSpan) {
        self.push_stmt(StatementKind::Assign(dest, rvalue), span);
    }

    pub(crate) fn operand_for_place(&self, place: Place, ty: Ty) -> Operand {
        if self.copies.is_copy(ty) {
            Operand::Copy(place)
        } else {
            Operand::Move(place)
        }
    }

    pub(crate) fn assign_unit(&mut self, dest: Place, span: SrcSpan) {
        self.assign(
            dest,
            Rvalue::Aggregate(Box::new(AggregateKind::Tuple), Vec::new()),
            span,
        );
    }

    fn lower_literal(&mut self, lit: Literal, ty: Ty) -> Constant {
        let kind = match lit {
            Literal::Int { .. } => {
                let text = literal_text(self.session, lit);
                ConstKind::Int(text.parse().unwrap_or_default())
            }
            Literal::Float { .. } => {
                let text = literal_text(self.session, lit);
                ConstKind::Float(text.parse().unwrap_or_default())
            }
            Literal::Str(s) => ConstKind::Str(s),
            Literal::Bool(b) => ConstKind::Bool(b),
            Literal::Char(c) => ConstKind::Char(c),
        };
        Constant { ty, kind }
    }

    fn lower_deref_place(&mut self, operand: impl Into<HirId>) -> Place {
        let operand = operand.into();
        let operand_ty = self.expr_ty(operand);
        let mut place = self.lower_place(operand);
        if matches!(
            self.tcx.kind(operand_ty),
            TyKind::Ref { .. } | TyKind::Iso(_)
        ) {
            place.projections.push(Projection::Deref);
        }
        place
    }

    fn lower_field_place(&mut self, base: impl Into<HirId>, member: crate::ast::Ident) -> Place {
        let base = base.into();
        let base_ty = self.expr_ty(base);
        let mut place = self.lower_place(base);
        let (peeled_ty, derefs) = self.peel_refs(base_ty);
        for _ in 0..derefs {
            place.projections.push(Projection::Deref);
        }
        let index = self.find_field_index(peeled_ty, member.text);
        place.projections.push(Projection::Field(index));
        place
    }

    pub(crate) fn peel_refs(&self, ty: Ty) -> (Ty, u32) {
        let mut current = ty;
        let mut count = 0;
        while let TyKind::Ref { base, .. } | TyKind::Iso(base) = *self.tcx.kind(current) {
            current = base;
            count += 1;
        }
        (current, count)
    }

    pub(crate) fn find_field_index(&self, ty: Ty, member: crate::ast::interner::Symbol) -> u32 {
        if matches!(self.tcx.kind(ty), TyKind::Tuple(_)) {
            return self
                .session
                .resolve(member)
                .parse::<u32>()
                .unwrap_or_else(|_| panic!("mir::lower: tuple field index is not a number"));
        }

        let TyKind::Adt { def, .. } = *self.tcx.kind(ty) else {
            panic!("mir::lower: field access on a non-struct, non-tuple type")
        };
        let s = self.hir.struct_(def);
        s.fields
            .iter()
            .position(|&f| self.hir.field(f).name.text == member)
            .unwrap_or_else(|| panic!("mir::lower: struct has no field matching {member:?}"))
            as u32
    }

    fn lower_index_place(
        &mut self,
        expr_id: HirId,
        base: impl Into<HirId>,
        index: impl Into<HirId>,
        span: SrcSpan,
    ) -> Place {
        let (base, index) = (base.into(), index.into());
        let base_ty = self.expr_ty(base);
        let (peeled, derefs) = self.peel_refs(base_ty);
        let mut place = self.lower_place(base);
        for _ in 0..derefs {
            place.projections.push(Projection::Deref);
        }

        match self.tcx.kind(peeled).clone() {
            TyKind::Array { .. } => {
                let usize_ty = self.tcx.mk_prim(PrimTy::Usize);
                let projection = self.lower_index_projection(index, usize_ty, span);
                self.assert_index_in_bounds(&place, &projection, usize_ty, span);
                place.projections.push(projection);
                place
            }

            _ => {
                assert!(
                    self.types.call(expr_id).is_some(),
                    "mir::lower: an index expression used as a place must resolve to `Index`"
                );
                // An indexed place's type is what `Index::index` returns: a reference to the
                // element. Uses that need the element itself, such as a deref or a method
                // receiver, peel that reference the same way they peel any other.
                let reference_ty = self.expr_ty(expr_id);
                let reference = self.new_temp(reference_ty, span);
                self.lower_call_like_into(
                    expr_id,
                    Place::from_local(reference),
                    crate::mir::AnyMode::Owned,
                    span,
                );
                Place::from_local(reference)
            }
        }
    }

    /// Returns whether `expr_id` is an index expression on a type that implements `Index`.
    pub(crate) fn is_overloaded_index(&mut self, expr_id: impl Into<HirId>) -> bool {
        let expr_id = expr_id.into();
        let ExprKind::Index { base, .. } = self.hir.expr(expr_id).kind.clone() else {
            return false;
        };
        let base_ty = self.expr_ty(base);
        let (peeled, _) = self.peel_refs(base_ty);
        !matches!(self.tcx.kind(peeled), TyKind::Array { .. })
    }

    /// Returns the place `expr_id` names for a write, which overloaded indexing cannot provide.
    fn lower_write_place(&mut self, expr_id: impl Into<HirId>) -> Place {
        let expr_id = expr_id.into();
        if let ExprKind::Index { base, index } = self.hir.expr(expr_id).kind.clone()
            && self.is_overloaded_index(expr_id)
        {
            let span = self.hir.expr(expr_id).span;
            let mut place = self.lower_index_place(expr_id, base, index, span);
            place.projections.push(Projection::Deref);
            return place;
        }
        self.lower_place(expr_id)
    }

    fn lower_index_projection(&mut self, index: HirId, usize_ty: Ty, span: SrcSpan) -> Projection {
        let constant_offset = match self.hir.expr(index).kind.clone() {
            ExprKind::Literal(lit @ Literal::Int { .. }) => {
                literal_text(self.session, lit).parse::<u32>().ok()
            }
            _ => None,
        };
        match constant_offset {
            Some(offset) => Projection::ConstantIndex(offset),
            None => {
                let index_operand = self.lower_operand(index);
                let index_local = self.new_temp(usize_ty, span);
                self.assign(
                    Place::from_local(index_local),
                    Rvalue::Cast {
                        operand: index_operand,
                        ty: usize_ty,
                        kind: CastKind::Primitive,
                    },
                    span,
                );
                Projection::Index(index_local)
            }
        }
    }

    fn assert_index_in_bounds(
        &mut self,
        place: &Place,
        projection: &Projection,
        usize_ty: Ty,
        span: SrcSpan,
    ) {
        let len_local = self.new_temp(usize_ty, span);
        self.assign(
            Place::from_local(len_local),
            Rvalue::Len(place.clone()),
            span,
        );

        let index_operand = match projection {
            Projection::ConstantIndex(offset) => Operand::Constant(Constant {
                ty: usize_ty,
                kind: ConstKind::Int(*offset as i128),
            }),
            Projection::Index(index_local) => Operand::Copy(Place::from_local(*index_local)),
            _ => unreachable!("projection is always ConstantIndex or Index here"),
        };
        let len_operand = Operand::Copy(Place::from_local(len_local));

        let bool_ty = self.tcx.mk_prim(PrimTy::Bool);
        let in_bounds_local = self.new_temp(bool_ty, span);
        self.assign(
            Place::from_local(in_bounds_local),
            Rvalue::BinaryOp(BinaryOp::Lt, index_operand.clone(), len_operand.clone()),
            span,
        );
        let assert_target = self.new_block();
        self.set_terminator(
            TerminatorKind::Assert {
                cond: Operand::Copy(Place::from_local(in_bounds_local)),
                expected: true,
                msg: AssertMessage::BoundsCheck {
                    len: len_operand,
                    index: index_operand,
                },
                target: assert_target,
            },
            span,
        );
        self.switch_to(assert_target);
    }

    fn lower_binary_into(
        &mut self,
        expr_id: HirId,
        op: BinaryOp,
        lhs: impl Into<HirId>,
        rhs: impl Into<HirId>,
        dest: Place,
        span: SrcSpan,
    ) {
        let (lhs, rhs) = (lhs.into(), rhs.into());

        if matches!(op, BinaryOp::And | BinaryOp::Or) {
            return self.lower_short_circuit_into(op, lhs, rhs, dest, span);
        }
        if self.types.call(expr_id).is_some() {
            return self.lower_trait_binary_into(expr_id, op, lhs, rhs, dest, span);
        }
        let lhs_ty = self.expr_ty(lhs);
        let (lhs_ty, lhs_operand) = self.lower_primitive_operand(lhs, lhs_ty);
        let rhs_ty = self.expr_ty(rhs);
        let (_, rhs_operand) = self.lower_primitive_operand(rhs, rhs_ty);
        self.lower_binary_op_into(op, lhs_operand, rhs_operand, dest, lhs_ty, span);
    }

    fn lower_primitive_operand(&mut self, expr_id: HirId, ty: Ty) -> (Ty, Operand) {
        if let TyKind::Ref { base, .. } = *self.tcx.kind(ty) {
            let mut place = self.lower_place(expr_id);
            place.projections.push(Projection::Deref);
            (base, self.operand_for_place(place, base))
        } else {
            (ty, self.lower_operand(expr_id))
        }
    }

    fn lower_trait_binary_into(
        &mut self,
        expr_id: HirId,
        op: BinaryOp,
        lhs: HirId,
        rhs: HirId,
        dest: Place,
        span: SrcSpan,
    ) {
        let (receiver, argument) = match op {
            BinaryOp::Le | BinaryOp::Gt => (rhs, lhs),
            _ => (lhs, rhs),
        };
        let negate = matches!(op, BinaryOp::Ne | BinaryOp::Le | BinaryOp::Ge);

        if !negate {
            self.lower_operator_call_into(
                expr_id,
                receiver.into(),
                vec![argument.into()],
                dest,
                span,
            );
            return;
        }

        let bool_ty = self.tcx.mk_prim(PrimTy::Bool);
        let result_local = self.new_temp(bool_ty, span);
        let result = Place::from_local(result_local);
        self.lower_operator_call_into(
            expr_id,
            receiver.into(),
            vec![argument.into()],
            result.clone(),
            span,
        );
        self.assign(
            dest,
            Rvalue::UnaryOp(UnaryOp::Not, Operand::Move(result)),
            span,
        );
    }

    fn lower_short_circuit_into(
        &mut self,
        op: BinaryOp,
        lhs: HirId,
        rhs: HirId,
        dest: Place,
        span: SrcSpan,
    ) {
        let lhs_operand = self.lower_operand(lhs);
        let rhs_block = self.new_block();
        let short_circuit_block = self.new_block();
        let join_block = self.new_block();

        let (true_target, false_target) = match op {
            BinaryOp::And => (rhs_block, short_circuit_block),
            BinaryOp::Or => (short_circuit_block, rhs_block),
            _ => unreachable!("only `&&`/`||` short-circuit"),
        };
        self.set_terminator(
            TerminatorKind::SwitchInt {
                discr: lhs_operand,
                targets: crate::mir::SwitchTargets {
                    values: vec![(1, true_target)],
                    otherwise: false_target,
                },
            },
            span,
        );

        self.switch_to(short_circuit_block);
        let short_value = matches!(op, BinaryOp::Or);
        let bool_ty = self.tcx.mk_prim(PrimTy::Bool);
        self.assign(
            dest.clone(),
            Rvalue::Use(Operand::Constant(Constant {
                ty: bool_ty,
                kind: ConstKind::Bool(short_value),
            })),
            span,
        );
        self.set_terminator(TerminatorKind::Goto { target: join_block }, span);

        self.switch_to(rhs_block);
        self.lower_expr_into(rhs, dest);
        self.set_terminator(TerminatorKind::Goto { target: join_block }, span);

        self.switch_to(join_block);
    }

    pub(super) fn lower_binary_op_into(
        &mut self,
        op: BinaryOp,
        lhs: Operand,
        rhs: Operand,
        dest: Place,
        operand_ty: Ty,
        span: SrcSpan,
    ) {
        let is_int = matches!(self.tcx.kind(operand_ty), TyKind::Primitive(p) if p.is_integer());
        let is_division = matches!(op, BinaryOp::Div | BinaryOp::Rem);
        let debug = self.mode == crate::driver::cli::Mode::Debug;

        if is_int && is_division {
            self.lower_division_guard(op, &rhs, operand_ty, span);
            if debug {
                self.lower_division_overflow_check(op, &lhs, &rhs, operand_ty, span);
            }
        }

        let checked =
            is_int && matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul) && debug;
        if checked {
            self.lower_checked_arithmetic(op, lhs, rhs, dest, operand_ty, span);
        } else {
            self.assign(dest, Rvalue::BinaryOp(op, lhs, rhs), span);
        }
    }

    fn lower_division_guard(&mut self, op: BinaryOp, rhs: &Operand, operand_ty: Ty, span: SrcSpan) {
        let assert_msg = if op == BinaryOp::Div {
            AssertMessage::DivisionByZero(rhs.clone())
        } else {
            AssertMessage::RemainderByZero(rhs.clone())
        };
        let zero = Operand::Constant(Constant {
            ty: operand_ty,
            kind: ConstKind::Int(0),
        });
        let bool_ty = self.tcx.mk_prim(PrimTy::Bool);
        let ne_zero_local = self.new_temp(bool_ty, span);
        self.assign(
            Place::from_local(ne_zero_local),
            Rvalue::BinaryOp(BinaryOp::Ne, rhs.clone(), zero),
            span,
        );
        let target = self.new_block();
        self.set_terminator(
            TerminatorKind::Assert {
                cond: Operand::Copy(Place::from_local(ne_zero_local)),
                expected: true,
                msg: assert_msg,
                target,
            },
            span,
        );
        self.switch_to(target);
    }

    fn lower_checked_arithmetic(
        &mut self,
        op: BinaryOp,
        lhs: Operand,
        rhs: Operand,
        dest: Place,
        operand_ty: Ty,
        span: SrcSpan,
    ) {
        let bool_ty = self.tcx.mk_prim(PrimTy::Bool);
        let pair_ty = self.tcx.mk_tuple(vec![operand_ty, bool_ty]);
        let pair_local = self.new_temp(pair_ty, span);
        self.assign(
            Place::from_local(pair_local),
            Rvalue::CheckedBinaryOp(op, lhs.clone(), rhs.clone()),
            span,
        );

        let overflowed = Place {
            local: pair_local,
            projections: vec![Projection::Field(1)],
        };
        let not_overflowed_local = self.new_temp(bool_ty, span);
        self.assign(
            Place::from_local(not_overflowed_local),
            Rvalue::UnaryOp(UnaryOp::Not, Operand::Copy(overflowed)),
            span,
        );

        let target = self.new_block();
        self.set_terminator(
            TerminatorKind::Assert {
                cond: Operand::Copy(Place::from_local(not_overflowed_local)),
                expected: true,
                msg: AssertMessage::Overflow(op, lhs, rhs),
                target,
            },
            span,
        );
        self.switch_to(target);

        let result = Place {
            local: pair_local,
            projections: vec![Projection::Field(0)],
        };
        self.assign(dest, Rvalue::Use(Operand::Move(result)), span);
    }

    fn lower_division_overflow_check(
        &mut self,
        op: BinaryOp,
        lhs: &Operand,
        rhs: &Operand,
        operand_ty: Ty,
        span: SrcSpan,
    ) {
        let TyKind::Primitive(prim) = *self.tcx.kind(operand_ty) else {
            return;
        };
        let Some(min) = signed_integer_min(prim) else {
            return;
        };

        let bool_ty = self.tcx.mk_prim(PrimTy::Bool);
        let rhs_is_neg_one = self.lower_equality_test(rhs, -1, operand_ty, bool_ty, span);

        let check_min = self.new_block();
        let done = self.new_block();
        self.set_terminator(
            TerminatorKind::SwitchInt {
                discr: Operand::Copy(Place::from_local(rhs_is_neg_one)),
                targets: crate::mir::SwitchTargets {
                    values: vec![(1, check_min)],
                    otherwise: done,
                },
            },
            span,
        );

        self.switch_to(check_min);
        let lhs_is_min = self.lower_equality_test(lhs, min, operand_ty, bool_ty, span);
        self.set_terminator(
            TerminatorKind::Assert {
                cond: Operand::Copy(Place::from_local(lhs_is_min)),
                expected: false,
                msg: AssertMessage::Overflow(op, lhs.clone(), rhs.clone()),
                target: done,
            },
            span,
        );
        self.switch_to(done);
    }

    fn lower_equality_test(
        &mut self,
        operand: &Operand,
        value: i128,
        operand_ty: Ty,
        bool_ty: Ty,
        span: SrcSpan,
    ) -> crate::mir::Local {
        let constant = Operand::Constant(Constant {
            ty: operand_ty,
            kind: ConstKind::Int(value),
        });
        let local = self.new_temp(bool_ty, span);
        self.assign(
            Place::from_local(local),
            Rvalue::BinaryOp(BinaryOp::Eq, operand.clone(), constant),
            span,
        );
        local
    }

    fn lower_ctor_into(
        &mut self,
        ty: Ty,
        payload: &[crate::hir::PayloadField],
        dest: Place,
        span: SrcSpan,
    ) {
        let TyKind::Adt { def, .. } = *self.tcx.kind(ty) else {
            panic!("mir::lower: a struct literal's type is not an Adt")
        };
        let s = self.hir.struct_(def);
        let fields = s.fields.clone();
        let operands = fields
            .iter()
            .map(|&field_id| {
                let name = self.hir.field(field_id).name.text;
                let written = payload
                    .iter()
                    .find(|f| f.name.text == name)
                    .unwrap_or_else(|| {
                        panic!("mir::lower: struct literal is missing a declared field")
                    });
                self.lower_operand(written.value)
            })
            .collect();
        self.assign(
            dest,
            Rvalue::Aggregate(
                Box::new(AggregateKind::Adt {
                    def,
                    variant: crate::mir::VariantIdx::from_usize(0),
                }),
                operands,
            ),
            span,
        );
    }

    fn lower_variant_into(
        &mut self,
        variant: Ident,
        ty: Ty,
        payload: &crate::hir::Payload,
        dest: Place,
        span: SrcSpan,
    ) {
        let (def, variant_idx) = self.variant_idx_for(ty, variant.text);
        let operands = self.lower_variant_payload_operands(def, variant_idx, payload);
        self.assign(
            dest,
            Rvalue::Aggregate(
                Box::new(AggregateKind::Adt {
                    def,
                    variant: variant_idx,
                }),
                operands,
            ),
            span,
        );
    }

    fn lower_variant_payload_operands(
        &mut self,
        def: crate::hir::DefId,
        variant_idx: crate::mir::VariantIdx,
        payload: &crate::hir::Payload,
    ) -> Vec<Operand> {
        match payload {
            crate::hir::Payload::None => Vec::new(),
            crate::hir::Payload::Single(id) => vec![self.lower_operand(*id)],
            crate::hir::Payload::Record(fields) => {
                let e = self.hir.enum_(def);
                let variant_hir_id = e.variants[variant_idx.index()];
                let crate::hir::VariantPayload::Record(declared) =
                    &self.hir.variant(variant_hir_id).payload
                else {
                    panic!("mir::lower: a record payload's variant is not declared as a record")
                };
                let declared = declared.clone();
                declared
                    .iter()
                    .map(|&field_id| {
                        let name = self.hir.field(field_id).name.text;
                        let written =
                            fields
                                .iter()
                                .find(|f| f.name.text == name)
                                .unwrap_or_else(|| {
                                    panic!("mir::lower: record payload is missing a declared field")
                                });
                        self.lower_operand(written.value)
                    })
                    .collect()
            }
        }
    }

    fn lower_try_into(&mut self, inner: impl Into<HirId>, ok_ty: Ty, dest: Place, span: SrcSpan) {
        let inner = inner.into();
        let scrutinee_ty = self.expr_ty(inner);
        let scrutinee_local = self.new_temp(scrutinee_ty, span);
        let scrutinee_place = Place::from_local(scrutinee_local);
        self.lower_expr_into(inner, scrutinee_place.clone());

        let TyKind::Adt { def, args } = self.tcx.kind(scrutinee_ty).clone() else {
            unreachable!("typeck accepts `?` only on `Result`/`Option`");
        };
        let is_result = Some(def)
            == self
                .hir
                .lang_items()
                .get(crate::langitems::LangItem::Result);
        let (ok_name, propagate_name) = if is_result {
            ("ok", "err")
        } else {
            ("some", "none")
        };
        let ok_idx = self.variant_idx_by_name(def, ok_name);
        let propagate_idx = self.variant_idx_by_name(def, propagate_name);

        let discr_local = self.lower_discriminant(&scrutinee_place, span);
        let ok_block = self.new_block();
        let propagate_block = self.new_block();
        self.set_terminator(
            TerminatorKind::SwitchInt {
                discr: Operand::Copy(Place::from_local(discr_local)),
                targets: crate::mir::SwitchTargets {
                    values: vec![(ok_idx.index() as u128, ok_block)],
                    otherwise: propagate_block,
                },
            },
            span,
        );

        self.switch_to(propagate_block);
        let kind = if is_result {
            TryKind::Result
        } else {
            TryKind::Option
        };
        self.lower_try_propagate(def, kind, propagate_idx, &scrutinee_place, &args, span);

        self.switch_to(ok_block);
        self.lower_try_ok(ok_idx, scrutinee_place, ok_ty, dest, span);
    }

    fn lower_discriminant(&mut self, place: &Place, span: SrcSpan) -> crate::mir::Local {
        let i32_ty = self.tcx.mk_prim(PrimTy::I32);
        let discr_local = self.new_temp(i32_ty, span);
        self.assign(
            Place::from_local(discr_local),
            Rvalue::Discriminant(place.clone()),
            span,
        );
        discr_local
    }

    fn lower_try_propagate(
        &mut self,
        def: crate::hir::DefId,
        kind: TryKind,
        propagate_idx: crate::mir::VariantIdx,
        scrutinee: &Place,
        args: &[Ty],
        span: SrcSpan,
    ) {
        let mut propagate_place = scrutinee.clone();
        propagate_place
            .projections
            .push(Projection::Downcast(propagate_idx));
        let propagate_operands = match kind {
            TryKind::Result => {
                propagate_place.projections.push(Projection::Field(0));
                vec![self.operand_for_place(propagate_place, args[1])]
            }
            TryKind::Option => vec![],
        };
        self.assign(
            Place::from_local(crate::mir::Local::RETURN_PLACE),
            Rvalue::Aggregate(
                Box::new(AggregateKind::Adt {
                    def,
                    variant: propagate_idx,
                }),
                propagate_operands,
            ),
            span,
        );
        let obligations = self.obligations_for_return();
        self.replay_obligations(&obligations);
        self.set_terminator(TerminatorKind::Return, span);
        let dead = self.new_block();
        self.switch_to(dead);
        self.set_terminator(TerminatorKind::Unreachable, span);
    }

    fn lower_try_ok(
        &mut self,
        ok_idx: crate::mir::VariantIdx,
        scrutinee: Place,
        ok_ty: Ty,
        dest: Place,
        span: SrcSpan,
    ) {
        let mut ok_place = scrutinee;
        ok_place.projections.push(Projection::Downcast(ok_idx));
        ok_place.projections.push(Projection::Field(0));
        let ok_operand = self.operand_for_place(ok_place, ok_ty);
        self.assign(dest, Rvalue::Use(ok_operand), span);
    }

    fn variant_idx_by_name(&self, def: crate::hir::DefId, name: &str) -> crate::mir::VariantIdx {
        let e = self.hir.enum_(def);
        let sym = self.session.intern(name);
        let index = e
            .variants
            .iter()
            .position(|&v| self.hir.variant(v).name.text == sym)
            .unwrap_or_else(|| panic!("mir::lower: enum has no variant named {name:?}"));
        crate::mir::VariantIdx::from_usize(index)
    }
}

pub(super) fn hir_local_id(local: HirLocal) -> HirId {
    match local {
        HirLocal::Param(id) | HirLocal::SelfParam(id) | HirLocal::Variable(id) => id,
    }
}

fn literal_text(session: &Session, lit: Literal) -> String {
    match lit {
        Literal::Int { value, .. } | Literal::Float { value, .. } => {
            session.resolve(value).to_string()
        }
        _ => unreachable!("literal_text is only called for Int/Float"),
    }
}

fn signed_integer_min(prim: PrimTy) -> Option<i128> {
    match prim {
        PrimTy::I8 => Some(i8::MIN as i128),
        PrimTy::I16 => Some(i16::MIN as i128),
        PrimTy::I32 => Some(i32::MIN as i128),
        PrimTy::I64 => Some(i64::MIN as i128),
        _ => None,
    }
}

fn variant_payload_of(args: &AccessArgs) -> Payload {
    match args {
        AccessArgs::None => Payload::None,
        AccessArgs::Call(args) => match args.as_slice() {
            [value] => Payload::Single((*value).into()),
            args => unreachable!(
                "typeck rejects a qualified variant carrying {} payload arguments",
                args.len()
            ),
        },
        AccessArgs::Record(fields) => Payload::Record(fields.clone()),
    }
}

fn any_mode_of_ty(tcx: &mut TyCtx, ty: Ty) -> crate::mir::AnyMode {
    match *tcx.kind(ty) {
        TyKind::Ref {
            mutability: Mutability::Mutable,
            ..
        } => crate::mir::AnyMode::RefMut,
        TyKind::Ref { .. } => crate::mir::AnyMode::Ref,
        _ => crate::mir::AnyMode::Owned,
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum TryKind {
    Option,
    Result,
}
