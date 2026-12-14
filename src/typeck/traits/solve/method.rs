use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use crate::ast::{Ident, Mutability, SelfMode, Symbol, UnaryOp};
use crate::diagnostics::typeck::expr::{
    report_untrusted_intrinsic, report_variant_base_not_a_type,
};
use crate::diagnostics::typeck::traits::method::{
    function_name_span, report_ambiguous_method, report_call_arg_count, report_call_arg_mismatch,
    report_dyn_method_mentions_self, report_dyn_self_by_value, report_field_is_a_method,
    report_no_method, report_no_receiver, report_not_callable, report_receiver_mode,
    report_receiver_not_a_place, report_receiver_type_unknown,
};
use crate::diagnostics::typeck::traits::name_of_trait;
use crate::diagnostics::typeck::{report_no_field, report_private_field, report_private_method};
use crate::driver::source::SrcSpan;
use crate::hir::{AccessArgs, DefId, ExprId, ExprKind, HirId, Node, OwnerNode, PayloadField, Res};
use crate::langitems::LangItem;
use crate::nameres::PrimTy;
use crate::typeck::Typeck;
use crate::typeck::check::expr::{DerefTarget, WrittenPayload};
use crate::typeck::ty::ctx::TyCtx;
use crate::typeck::ty::visitor::{self, TypeVisitor};
use crate::typeck::ty::{InferVar, Ty, TyKind};

/// The callee, its enclosing `impl`/`trait` type arguments, and its own type arguments.
type CallInstantiation = (DefId, Vec<Ty>, Vec<Ty>);

/// A function that a method call could resolve to with the substitution mapping its
/// generic parameters to the concrete types they stand for at this call site.
#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    /// The function this candidate calls if selected.
    method: DefId,
    source: CandidateSource,
    /// What `Self` denotes in `method`'s signature, always the receiver type
    /// [`peel_receiver`](Typeck::peel_receiver) produced.
    self_ty: Ty,

    /// Maps each generic parameter's `HirId` to the concrete type it stands for here: for
    /// `impl<T> Wrap<T> { fun get(&self) -> T }` called on `Wrap<i32>`, `subst` maps `T`'s
    /// `HirId` to `i32`. The method's own parameters go through [`Typeck::instantiate_method`].
    subst: HashMap<HirId, Ty>,

    /// The arguments of the trait this candidate implements, in declared order. Empty for an
    /// inherent method.
    trait_args: Vec<Ty>,

    /// The `impl` block this candidate came from and the arguments its own generic parameters
    /// were matched to, in declared order. `None` when the candidate comes from a bound in scope
    /// or from a `dyn` receiver, neither of which is backed by a block.
    impl_block_origin: Option<(DefId, Vec<Ty>)>,
}

#[derive(Clone, Copy)]
enum OnUnknownReceiver {
    Defer,
    Report,
}

struct PendingMethodCall {
    id: HirId,
    receiver: HirId,
    member: Ident,
    args: Vec<ExprId>,
    result: Ty,
}

/// Where a candidate's method was declared.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CandidateSource {
    /// An `impl Foo { .. }` block with no trait.
    Inherent,
    Trait(DefId),
}

/// An indirection [`Typeck::peel_receiver`] strips from a receiver type on the way to the type
/// its methods are looked up on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Layer {
    /// A reference, carrying its mutability.
    Ref(Mutability),
    /// The `any T` indirection.
    Any,
    /// The `iso T` indirection.
    Iso,
}

/// What checking a chosen method call resolved to: the method, the types its generic parameters
/// stand for, the `impl` block it came from with the types that block's parameters stand for,
/// and the receiver type. Recorded once checking is done.
struct ResolvedMethodCall {
    method: DefId,
    generics: Vec<Ty>,
    impl_block: Option<(DefId, Vec<Ty>)>,
    trait_args: Vec<Ty>,
    self_ty: Ty,
}

/// Collects every integer or float inference variable inside a type, so a pending call can
/// close them before a header is matched against the receiver rigidly.
struct CollectNumericVars<'a>(&'a mut Vec<Ty>);

impl TypeVisitor for CollectNumericVars<'_> {
    type Output = ();

    fn visit(&mut self, tcx: &TyCtx, ty: Ty) -> ControlFlow<()> {
        if matches!(
            tcx.kind(ty),
            TyKind::Var(InferVar::Int(_) | InferVar::Float(_))
        ) {
            self.0.push(ty);
        }
        ControlFlow::Continue(())
    }
}

impl<'hir> Typeck<'hir> {
    // -----------------------------------------------------------------
    // The two expression forms
    // -----------------------------------------------------------------

    /// Checks a `.` access expression, dispatching to a variant reached through its enum, a
    /// method call, or a plain field read.
    pub(crate) fn check_access(
        &mut self,
        id: impl Into<HirId>,
        base: impl Into<HirId>,
        member: Ident,
        args: &'hir AccessArgs,
    ) -> Ty {
        let (id, base) = (id.into(), base.into());
        // A base naming a type rather than a value means `Shape.circle(1.0)`: a variant reached
        // through its enum. This has to be split off first, because a type-position path has no
        // type of its own and both the method and the field path start by asking for one.
        if let Some(self_ty) = self.named_type_of_base(base) {
            // Recorded so the base is not left as the one expression node in the body without a
            // type. It is the enum the variant is being built on, which is also what the whole
            // access produces.
            self.results.types.record(base, self_ty);
            let span = self.hir.expr(id).span;
            return self.check_variant_of(
                self_ty,
                member,
                WrittenPayload::from_access_args(args),
                span,
            );
        }

        match args {
            AccessArgs::Call(args) => self.check_method_call(id, base, member, args),
            AccessArgs::None => self.check_field(base, member),
            // A brace payload is the one access form the grammar pins to a variant, so a base
            // that names a value cannot be one -- there is no field or method spelled with
            // braces to fall back to.
            AccessArgs::Record(fields) => self.check_record_access(base, fields),
        }
    }

    /// Checks an access written with braces, such as `Shape { .. }` or `value { .. }`. The
    /// grammar pins this form to a variant, so a base that names a value is always reported.
    fn check_record_access(&mut self, base: HirId, fields: &[PayloadField]) -> Ty {
        let base_ty = self.check_ty(base);
        if !matches!(self.tcx.kind(base_ty), TyKind::Error) {
            report_variant_base_not_a_type(self.session, self.hir.expr(base).span);
        }
        for field in fields {
            self.check_ty(field.value);
        }
        self.tcx.error()
    }

    /// Checks a call expression `callee(args)`.
    pub(crate) fn check_call(
        &mut self,
        id: impl Into<HirId>,
        callee: impl Into<HirId>,
        args: &[ExprId],
        span: SrcSpan,
    ) -> (Ty, Option<(HirId, Option<CallInstantiation>)>) {
        let (id, callee) = (id.into(), callee.into());
        self.check_library_only_intrinsic_call(id, callee);
        let (sig, instantiation) = self.callee_sig(callee);

        let TyKind::Fun { params, ret } = self.tcx.kind(sig).clone() else {
            // Every argument is still checked here, so a mistake inside one of them is reported
            // alongside this diagnostic rather than only once the callee is fixed.
            for &arg in args {
                self.check_ty(arg);
            }
            if !matches!(self.tcx.kind(sig), TyKind::Error) {
                report_not_callable(self.display_cx(), sig, span);
            }
            return (self.tcx.error(), None);
        };

        self.check_args(&params, args, "this call", span);
        let ret = ret.unwrap_or_else(|| self.tcx.unit());
        (ret, Some((callee, instantiation)))
    }

    /// Reports a direct call to a compiler intrinsic when the call is written outside the
    /// compiler's own libraries.
    fn check_library_only_intrinsic_call(&mut self, id: HirId, callee: HirId) {
        let ExprKind::Path(path) = &self.hir.expr(callee).kind else {
            return;
        };
        let Res::Function(def) = path.res else {
            return;
        };
        let library_only = LangItem::ALL
            .iter()
            .copied()
            .any(|item| item.is_library_only() && self.hir.lang_items().get(item) == Some(def));
        if !library_only {
            return;
        }

        let span = self.hir.expr(id).span;
        let in_library = self
            .session
            .file_containing(span.begin())
            .is_some_and(|file| file.origin.is_library());
        if !in_library {
            report_untrusted_intrinsic(self.session, span);
        }
    }

    /// Records what a checked call resolved to: the target the MIR addresses it by, and the
    /// bounds its instantiation raises.
    pub(crate) fn record_call_resolution(
        &mut self,
        id: HirId,
        callee: HirId,
        instantiation: Option<CallInstantiation>,
        span: SrcSpan,
    ) {
        if let Some((def, impl_args, function_args)) = instantiation {
            let resolved_function_args = self.resolve_all(&function_args);
            let resolved_impl_args = self.resolve_all(&impl_args);
            self.register_bound_obligations(def, &resolved_function_args, span, callee.owner);
            if let Some(parent) = self.hir.parent(def)
                && matches!(
                    self.hir.def(parent),
                    OwnerNode::ImplBlock(_) | OwnerNode::Trait(_)
                )
            {
                self.register_bound_obligations(parent, &resolved_impl_args, span, callee.owner);
            }
            self.results.types.record_method_call(
                id,
                def,
                resolved_function_args,
                resolved_impl_args,
                Vec::new(),
                None,
            );
        } else if let ExprKind::Path(path) = &self.hir.expr(callee).kind
            && let Res::Function(def) = path.res
        {
            // A named, non-generic function has nothing to instantiate, but MIR lowering still
            // needs a resolved call target to address it by `DefId` directly.
            self.results.types.record_call(id, def, Vec::new());
        }
    }

    fn callee_sig(&mut self, callee: HirId) -> (Ty, Option<CallInstantiation>) {
        let Some((def, impl_generics, function_generics)) = self.generic_callee(callee) else {
            // Anything else, a closure, a field holding a function, or a call to something with
            // no parameters of its own, has nothing to instantiate, so its type is already the
            // signature.
            return (self.check_ty(callee), None);
        };

        let sig = self.check_ty(def.owner_id());
        let impl_args: Vec<Ty> = impl_generics
            .iter()
            .map(|_| self.tcx.next_infer_var())
            .collect();
        let function_args: Vec<Ty> = function_generics
            .iter()
            .map(|_| self.tcx.next_infer_var())
            .collect();
        let subst: HashMap<HirId, Ty> = impl_generics
            .into_iter()
            .zip(impl_args.iter().copied())
            .chain(
                function_generics
                    .into_iter()
                    .zip(function_args.iter().copied()),
            )
            .collect();
        let sig = self.subst_ty(sig, &subst);

        // Recorded rather than left to `check_ty`, so the type the table holds for this node is the
        // one the call was actually checked against.
        self.results.types.record(callee, sig);
        (sig, Some((def, impl_args, function_args)))
    }

    fn generic_callee(&self, callee: HirId) -> Option<(DefId, Vec<HirId>, Vec<HirId>)> {
        let ExprKind::Path(path) = &self.hir.expr(callee).kind else {
            return None;
        };
        let Res::Function(def) = path.res else {
            return None;
        };
        let OwnerNode::Function(function) = self.hir.def(def) else {
            return None;
        };
        let impl_generics = match self.hir.parent(def).map(|parent| self.hir.def(parent)) {
            Some(OwnerNode::ImplBlock(impl_block)) => impl_block.impl_generics.clone(),
            Some(OwnerNode::Trait(trait_)) => trait_.generics.clone(),
            _ => Vec::new(),
        };
        let function_generics = function.generics.clone();
        (!impl_generics.is_empty() || !function_generics.is_empty()).then_some((
            def,
            impl_generics,
            function_generics,
        ))
    }

    /// Resolves every type in `tys` to what the unifier currently knows it stands for.
    pub(crate) fn resolve_all(&mut self, tys: &[Ty]) -> Vec<Ty> {
        tys.iter()
            .map(|&ty| self.unifier.find_deep(&mut self.tcx, ty))
            .collect()
    }

    // -----------------------------------------------------------------
    // Method calls
    // -----------------------------------------------------------------

    /// Checks a method call `receiver.member(args)`, where `id` names the call expression
    /// itself.
    pub(crate) fn check_method_call(
        &mut self,
        id: impl Into<HirId>,
        receiver: impl Into<HirId>,
        member: Ident,
        args: &[ExprId],
    ) -> Ty {
        self.method_call(
            id.into(),
            receiver.into(),
            member,
            args,
            OnUnknownReceiver::Defer,
        )
    }

    fn method_call(
        &mut self,
        id: HirId,
        receiver: HirId,
        member: Ident,
        args: &[ExprId],
        unknown_receiver_action: OnUnknownReceiver,
    ) -> Ty {
        let owner = receiver.owner;
        let receiver_ty = self.check_ty_as_place(receiver);

        // Step 1: the receiver's type must already be known. Resolution picks a candidate from
        // what the receiver's type is, so unlike a trait bound it cannot be answered against a
        // type that is still open.
        if matches!(self.tcx.kind(receiver_ty), TyKind::Var(_)) {
            return match unknown_receiver_action {
                OnUnknownReceiver::Defer => self.pending_call_type(),
                OnUnknownReceiver::Report => {
                    report_receiver_type_unknown(
                        self.session,
                        member,
                        self.hir.expr(receiver).span,
                    );
                    self.check_unresolved_call_args(args)
                }
            };
        }
        if matches!(self.tcx.kind(receiver_ty), TyKind::Error) {
            return self.check_unresolved_call_args(args);
        }

        // Step 2: `into_iter` may be implemented by the receiver type itself, so reference
        // receivers such as `&Vector<T>` select their own shared or mutable iterator. Every
        // other method keeps the usual reference-peeling lookup.
        let unpeeled = if member.text == self.session.intern("into_iter") {
            self.method_candidates(receiver_ty, member.text, owner)
        } else {
            Vec::new()
        };
        let (base, layers, candidates) = if !unpeeled.is_empty() {
            (receiver_ty, Vec::new(), unpeeled)
        } else {
            let (base, layers) = self.peel_receiver(receiver_ty);
            let candidates = self.method_candidates(base, member.text, owner);
            (base, layers, candidates)
        };

        // Step 3: report a missing method if neither lookup found one.
        if candidates.is_empty() {
            if matches!(unknown_receiver_action, OnUnknownReceiver::Defer)
                && self.mentions_infer_var(receiver_ty)
            {
                return self.pending_call_type();
            }
            if self.has_private_inherent_method(base, member.text, owner) {
                report_private_method(self.session, member);
                return self.check_unresolved_call_args(args);
            }
            report_no_method(self.display_cx(), member, base);
            return self.check_unresolved_call_args(args);
        }

        // Step 4: choose exactly one candidate, or report why the call is ambiguous.
        let Some(chosen) = self.select_candidate(&candidates, member) else {
            return self.check_unresolved_call_args(args);
        };

        // Step 5: check the receiver and arguments against the chosen method's signature.
        let (ret, resolved) =
            self.check_chosen_method(id, &chosen, receiver, &layers, member, args);
        self.record_resolved_method(id, receiver, resolved);
        ret
    }

    // -----------------------------------------------------------------
    // Pending method calls
    // -----------------------------------------------------------------

    fn pending_call_type(&mut self) -> Ty {
        self.tcx.next_infer_var()
    }

    pub(crate) fn resolve_pending_method_calls(&mut self, owner: DefId) {
        loop {
            let pending = self.pending_method_calls(owner);
            if pending.is_empty() {
                break;
            }
            for call in pending {
                self.resolve_pending_method_call(&call);
            }
        }
    }

    fn pending_method_calls(&self, owner: DefId) -> Vec<PendingMethodCall> {
        let mut pending: Vec<PendingMethodCall> = self
            .annotations_of(owner)
            .into_iter()
            .filter_map(|(id, result)| {
                if self.results.types.call(id).is_some()
                    || !matches!(self.tcx.kind(result), TyKind::Var(_))
                {
                    return None;
                }
                let Node::Expr(expr) = self.hir.node(id) else {
                    return None;
                };
                let ExprKind::Access {
                    base,
                    member,
                    args: AccessArgs::Call(args),
                } = &expr.kind
                else {
                    return None;
                };
                Some(PendingMethodCall {
                    id,
                    receiver: (*base).into(),
                    member: *member,
                    args: args.clone(),
                    result,
                })
            })
            .collect();

        pending.sort_by_key(|call| match *self.tcx.kind(call.result) {
            TyKind::Var(InferVar::Any(index)) => index,
            _ => u32::MAX,
        });
        pending
    }

    fn resolve_pending_method_call(&mut self, call: &PendingMethodCall) {
        let receiver_ty = self.check_ty_as_place(call.receiver);
        self.commit_numeric_defaults(receiver_ty);

        let found = self.method_call(
            call.id,
            call.receiver,
            call.member,
            &call.args,
            OnUnknownReceiver::Report,
        );

        if matches!(self.tcx.kind(found), TyKind::Error) {
            self.results.types.record(call.id, found);
        } else {
            let _ = self.unifier.unify(&self.tcx, call.result, found);
        }
    }

    pub(crate) fn commit_numeric_defaults(&mut self, ty: Ty) {
        let resolved = self.unifier.find_deep(&mut self.tcx, ty);

        let mut numeric_vars = Vec::new();
        visitor::walk_all(
            &mut CollectNumericVars(&mut numeric_vars),
            &self.tcx,
            resolved,
        );

        for var in numeric_vars {
            let default = match *self.tcx.kind(var) {
                TyKind::Var(InferVar::Int(_)) => self.tcx.mk_prim(PrimTy::I32),
                TyKind::Var(InferVar::Float(_)) => self.tcx.mk_prim(PrimTy::F64),
                _ => unreachable!("only numeric variables were collected"),
            };
            let _ = self.unifier.unify(&self.tcx, var, default);
        }
    }

    /// Returns whether `ty` still contains an inference variable once resolved.
    pub(crate) fn mentions_infer_var(&mut self, ty: Ty) -> bool {
        let resolved = self.unifier.find_deep(&mut self.tcx, ty);
        visitor::any_ty(&self.tcx, resolved, |tcx, ty| {
            matches!(tcx.kind(ty), TyKind::Var(_))
        })
    }

    /// Instantiates `chosen`'s signature at this call site, checks the receiver against its
    /// self mode, and checks the argument list against its parameters. Returns the call's type
    /// and what the call resolved to.
    fn check_chosen_method(
        &mut self,
        id: HirId,
        chosen: &Candidate,
        receiver: HirId,
        layers: &[Layer],
        member: Ident,
        args: &[ExprId],
    ) -> (Ty, ResolvedMethodCall) {
        let span = self.hir.expr(id).span;
        let mode = self.receiver_mode(chosen.method);
        let block_subst = self.method_block_subst(chosen);

        let mut subst = chosen.subst.clone();
        subst.extend(block_subst.iter().map(|(&param, &ty)| (param, ty)));

        let (params, ret, fresh) = self.instantiate_method(chosen.method, &subst, chosen.self_ty);
        self.check_chosen_method_receiver(chosen, mode, receiver, layers, member, span);

        // A method's `self` counts as its first parameter (see
        // [`collect_function`](Typeck::collect_function)), and it was already checked above by
        // `check_receiver`, so the written arguments start at index one.
        let expected = &params[usize::from(mode.is_some())..];
        let name = format!("`{}`", self.session.resolve(member.text));
        self.check_args(expected, args, &name, span);

        let resolved = self.resolve_chosen_method_call(chosen, &subst, &block_subst, &fresh);
        (ret.unwrap_or_else(|| self.tcx.unit()), resolved)
    }

    // A block's parameters need not all appear in its self type, such as `V` in
    // `impl<V, T: Index<usize, V>> iso T with Index<usize, V>`. Those are inferred from
    // the call's arguments and result, so the chosen call starts them as fresh variables.
    // A parameter the self type mentions is fixed by the header instead, even when the
    // header match recorded no binding for it.
    fn method_block_subst(&mut self, chosen: &Candidate) -> HashMap<HirId, Ty> {
        let mut block_subst = HashMap::new();
        if let Some((block, origin_args)) = &chosen.impl_block_origin {
            let generics = self.declared_generics(*block);
            for (&param, &arg) in generics.iter().zip(origin_args) {
                block_subst.insert(param, arg);
            }

            let self_ty = self.implemented_type(*block);
            for &param in generics {
                let unbound = block_subst.get(&param).is_some_and(
                    |&ty| matches!(*self.tcx.kind(ty), TyKind::Generic(id) if id == param),
                );
                if !unbound {
                    continue;
                }
                let fixed_by_header = crate::typeck::ty::visitor::any_ty(
                    &self.tcx,
                    self_ty,
                    |tcx, ty| matches!(tcx.kind(ty), TyKind::Generic(id) if *id == param),
                );
                if !fixed_by_header {
                    let var = self.tcx.next_infer_var();
                    block_subst.insert(param, var);
                }
            }
        }
        block_subst
    }

    fn check_chosen_method_receiver(
        &mut self,
        chosen: &Candidate,
        mode: Option<SelfMode>,
        receiver: HirId,
        layers: &[Layer],
        member: Ident,
        span: SrcSpan,
    ) {
        let mut layers = layers.to_vec();
        if mode == Some(SelfMode::Mutable)
            && let ExprKind::Index { base, index } = self.hir.expr(receiver).kind.clone()
        {
            let reference = self.check_index_mut(receiver, base, index, span);
            if let TyKind::Ref {
                mutability: Mutability::Mutable,
                ..
            } = *self.tcx.kind(reference)
            {
                layers = vec![Layer::Ref(Mutability::Mutable)];
            }
        }

        match mode {
            Some(mode) => self.check_receiver(mode, receiver, &layers, member, chosen.method),
            None => report_no_receiver(self.session, self.hir, member, chosen.method),
        }

        if let TyKind::Dyn { .. } = self.tcx.kind(chosen.self_ty) {
            self.check_dyn_method_usable(chosen.method, mode, member);
        }
    }

    fn resolve_chosen_method_call(
        &mut self,
        chosen: &Candidate,
        subst: &HashMap<HirId, Ty>,
        block_subst: &HashMap<HirId, Ty>,
        fresh: &[Ty],
    ) -> ResolvedMethodCall {
        let trait_args: Vec<Ty> = chosen
            .trait_args
            .iter()
            .map(|&arg| self.subst_ty(arg, subst))
            .collect();
        let impl_block = chosen.impl_block_origin.as_ref().map(|(block, _)| {
            let args = self.instantiated_generics(self.declared_generics(*block), block_subst);
            (*block, self.resolve_all(&args))
        });
        ResolvedMethodCall {
            method: chosen.method,
            generics: self.resolve_all(fresh),
            impl_block,
            trait_args: self.resolve_all(&trait_args),
            self_ty: chosen.self_ty,
        }
    }

    /// Returns whether an `impl` block or bound supplies the operator method `member` for
    /// `operand`, with the trait's first argument matching `other`.
    pub(crate) fn operator_trait_holds(
        &mut self,
        operand: Ty,
        other: Ty,
        trait_def: DefId,
        member: Symbol,
        owner: DefId,
    ) -> bool {
        self.find_operator_candidate(operand, other, trait_def, member, owner)
            .is_some()
    }

    fn find_operator_candidate(
        &mut self,
        operand: Ty,
        other: Ty,
        trait_def: DefId,
        member: Symbol,
        owner: DefId,
    ) -> Option<Candidate> {
        let candidates = self.method_candidates(operand, member, owner);
        candidates.into_iter().find(|candidate| {
            matches!(candidate.source, CandidateSource::Trait(def) if def == trait_def)
                && candidate
                    .trait_args
                    .first()
                    .is_none_or(|&arg| self.unifier.unify(&self.tcx, arg, other).is_ok())
        })
    }

    /// Records the operator's resolved call and returns the method's return type, which is what
    /// an operator with an associated output type produces.
    pub(crate) fn record_operator_trait_call(
        &mut self,
        id: HirId,
        receiver: HirId,
        operand: Ty,
        other: Ty,
        trait_def: DefId,
        member: Symbol,
    ) -> Option<Ty> {
        let chosen =
            self.find_operator_candidate(operand, other, trait_def, member, receiver.owner)?;

        let (_, ret, fresh) = self.instantiate_method(chosen.method, &chosen.subst, chosen.self_ty);
        let resolved = ResolvedMethodCall {
            method: chosen.method,
            generics: self.resolve_all(&fresh),
            impl_block: chosen
                .impl_block_origin
                .as_ref()
                .map(|(block, args)| (*block, self.resolve_all(args))),
            trait_args: self.resolve_all(&chosen.trait_args),
            self_ty: chosen.self_ty,
        };
        self.record_resolved_method(id, receiver, resolved);
        ret
    }

    /// Records a resolved method call and the bounds it raises. An `impl` block's own bounds
    /// condition the methods it offers: `impl<T: Show> Wrap<T>` only gives its methods to a
    /// `Wrap<T>` whose `T` implements `Show`.
    fn record_resolved_method(&mut self, id: HirId, receiver: HirId, resolved: ResolvedMethodCall) {
        let span = self.hir.expr(id).span;
        self.register_bound_obligations(resolved.method, &resolved.generics, span, receiver.owner);

        let impl_args = match resolved.impl_block {
            Some((block, args)) => {
                self.register_bound_obligations(block, &args, span, receiver.owner);
                args
            }
            None => Vec::new(),
        };

        self.results.types.record_method_call(
            id,
            resolved.method,
            resolved.generics,
            impl_args,
            resolved.trait_args,
            Some(resolved.self_ty),
        );
    }

    pub(crate) fn method_candidates(
        &mut self,
        base: Ty,
        member: Symbol,
        owner: DefId,
    ) -> Vec<Candidate> {
        let mut candidates = self.candidates_from_impl_blocks(base, member);
        candidates.extend(self.candidates_from_dyn(base, member));
        candidates.extend(self.candidates_from_bounds(base, member, owner));
        candidates.retain(|candidate| match candidate.source {
            CandidateSource::Inherent => self.is_visible_from(
                self.hir.module_of(candidate.method),
                owner,
                self.hir.function(candidate.method).visibility,
            ),
            CandidateSource::Trait(_) => true,
        });

        deduplicate_candidates(candidates)
    }

    /// Returns whether `base` declares an inherent method named `member` that `owner` may not call.
    fn has_private_inherent_method(&mut self, base: Ty, member: Symbol, owner: DefId) -> bool {
        let Some(head) = self.type_head(base) else {
            return false;
        };
        for block in self.results.impls.for_type(head).to_vec() {
            let Some(candidate) = self.candidate_from_impl_block(block, base, member) else {
                continue;
            };
            if matches!(candidate.source, CandidateSource::Inherent)
                && !self.is_visible_from(
                    self.hir.module_of(candidate.method),
                    owner,
                    self.hir.function(candidate.method).visibility,
                )
            {
                return true;
            }
        }
        false
    }

    /// Returns candidates from the inherent and trait `impl` blocks keyed on the head of the
    /// self type -- a struct, enum, primitive, tuple, array, reference, function type, or `iso`.
    fn candidates_from_impl_blocks(&mut self, base: Ty, member: Symbol) -> Vec<Candidate> {
        let Some(head) = self.type_head(base) else {
            return Vec::new();
        };
        self.results
            .impls
            .for_type(head)
            .to_vec()
            .into_iter()
            .filter_map(|block| self.candidate_from_impl_block(block, base, member))
            .collect()
    }

    fn candidates_from_dyn(&mut self, base: Ty, member: Symbol) -> Vec<Candidate> {
        let TyKind::Dyn { trait_, args } = self.tcx.kind(base).clone() else {
            return Vec::new();
        };
        let Some(method) = self.trait_method(trait_, member) else {
            return Vec::new();
        };
        vec![Candidate {
            method,
            source: CandidateSource::Trait(trait_),
            self_ty: base,
            subst: self.trait_subst(trait_, &args),
            trait_args: args,
            impl_block_origin: None,
        }]
    }

    /// Returns candidates from the bounds in scope, the only step that can answer for a receiver
    /// whose type is a bare parameter, since a parameter is not in the index at all.
    fn candidates_from_bounds(&mut self, base: Ty, member: Symbol, owner: DefId) -> Vec<Candidate> {
        self.bounds_env(owner)
            .bounds
            .into_iter()
            .filter(|bound| bound.self_ty == base)
            .filter_map(|bound| {
                let method = self.trait_method(bound.trait_.def, member)?;
                Some(Candidate {
                    method,
                    source: CandidateSource::Trait(bound.trait_.def),
                    self_ty: base,
                    subst: self.trait_subst(bound.trait_.def, &bound.trait_.args),
                    trait_args: bound.trait_.args.clone(),
                    impl_block_origin: None,
                })
            })
            .collect()
    }

    fn candidate_from_impl_block(
        &mut self,
        block: DefId,
        base: Ty,
        member: Symbol,
    ) -> Option<Candidate> {
        let subst = self.header_applies(block, base)?;
        let generics = self.declared_generics(block);

        let provided = self.method_in_block(block, member);
        let block_origin = Some((block, self.instantiated_generics(generics, &subst)));

        let Some(trait_ref) = self.results.impls.trait_of(block).cloned() else {
            return provided.map(|method| Candidate {
                method,
                source: CandidateSource::Inherent,
                self_ty: base,
                subst,
                trait_args: Vec::new(),
                impl_block_origin: block_origin,
            });
        };

        let declared = self.trait_method(trait_ref.def, member)?;
        let source = CandidateSource::Trait(trait_ref.def);

        let trait_args: Vec<Ty> = trait_ref
            .args
            .iter()
            .map(|&arg| self.subst_ty(arg, &subst))
            .collect();

        match provided {
            Some(method) => Some(Candidate {
                method,
                source,
                self_ty: base,
                subst,
                trait_args,
                impl_block_origin: block_origin,
            }),
            None => {
                let subst = self.trait_subst(trait_ref.def, &trait_args);
                Some(Candidate {
                    method: declared,
                    source,
                    self_ty: base,
                    subst,
                    trait_args,
                    impl_block_origin: block_origin,
                })
            }
        }
    }

    fn instantiated_generics(&mut self, generics: &[HirId], subst: &HashMap<HirId, Ty>) -> Vec<Ty> {
        generics
            .iter()
            .map(|&param| {
                subst
                    .get(&param)
                    .copied()
                    .unwrap_or_else(|| self.tcx.mk_generic(param))
            })
            .collect()
    }

    fn select_candidate(&self, candidates: &[Candidate], member: Ident) -> Option<Candidate> {
        if let Some(inherent) = candidates
            .iter()
            .find(|candidate| candidate.source == CandidateSource::Inherent)
        {
            return Some(inherent.clone());
        }

        match candidates {
            [only] => Some(only.clone()),
            [] => unreachable!("select_candidate is only asked about a non-empty candidate list"),
            ambiguous_candidates => {
                let names: Vec<(crate::ast::interner::Resolved, SrcSpan)> = ambiguous_candidates
                    .iter()
                    .map(|candidate| {
                        let CandidateSource::Trait(def) = candidate.source else {
                            unreachable!(
                                "an inherent candidate wins outright, so it is never ambiguous"
                            );
                        };
                        (
                            name_of_trait(self.session, self.hir, def),
                            function_name_span(self.hir, candidate.method),
                        )
                    })
                    .collect();
                let candidates: Vec<(&str, SrcSpan)> = names
                    .iter()
                    .map(|(name, span)| (name.as_ref(), *span))
                    .collect();
                report_ambiguous_method(self.session, member, &candidates);
                None
            }
        }
    }

    // -----------------------------------------------------------------
    // Signatures
    // -----------------------------------------------------------------

    fn instantiate_method(
        &mut self,
        method: DefId,
        subst: &HashMap<HirId, Ty>,
        self_ty: Ty,
    ) -> (Vec<Ty>, Option<Ty>, Vec<Ty>) {
        let function = self.hir.function(method);
        let generics = function.generics.clone();

        let mut subst = subst.clone();
        let mut fresh = Vec::with_capacity(generics.len());
        for param in generics {
            let var = self.tcx.next_infer_var();
            subst.insert(param, var);
            fresh.push(var);
        }

        let (params, ret) = self
            .signature(method)
            .expect("collect_function records every method's own signature");

        let params = params
            .into_iter()
            .map(|ty| self.subst_sig_ty(ty, &subst, self_ty))
            .collect();
        let ret = ret.map(|ty| self.subst_sig_ty(ty, &subst, self_ty));
        (params, ret, fresh)
    }

    // -----------------------------------------------------------------
    // Receivers
    // -----------------------------------------------------------------

    /// Strips the `&`, `&mut`, `any`, and `iso dyn` layers off a receiver
    pub(crate) fn peel_receiver(&self, ty: Ty) -> (Ty, Vec<Layer>) {
        let mut layers = Vec::new();
        let mut current = ty;
        loop {
            match *self.tcx.kind(current) {
                TyKind::Ref { base, mutability } => {
                    layers.push(Layer::Ref(mutability));
                    current = base;
                }
                TyKind::Any(base) => {
                    layers.push(Layer::Any);
                    current = base;
                }
                // `iso T` dereferences to `T` the same way a reference does, so `x.foo()` on an
                // owned pointer reaches the pointee's methods without writing `(*x).foo()`.
                TyKind::Iso(base) => {
                    layers.push(Layer::Iso);
                    current = base;
                }
                _ => return (current, layers),
            }
        }
    }

    /// Checks that a method reached through a `dyn` receiver is usable: it must borrow its
    /// receiver and must not mention `Self` in any other parameter or in its return type.
    fn check_dyn_method_usable(&mut self, method: DefId, mode: Option<SelfMode>, member: Ident) {
        self.check_dyn_receiver_mode(method, mode, member);
        self.check_dyn_signature_mentions_self(method, member);
    }

    /// Checks that a `dyn` method borrows its receiver; running by value would move it out of the
    /// vtable.
    fn check_dyn_receiver_mode(&self, method: DefId, mode: Option<SelfMode>, member: Ident) {
        if mode == Some(SelfMode::Move) {
            report_dyn_self_by_value(self.session, self.hir, member, method);
        }
    }

    /// Checks that a `dyn` method's signature does not mention `Self` outside its receiver.
    fn check_dyn_signature_mentions_self(&mut self, method: DefId, member: Ident) {
        let function = self.hir.function(method);
        let (params, ret) = self.signature(method).unwrap_or_default();
        let self_param_takes = usize::from(function.self_param.is_some());
        for param in params.iter().skip(self_param_takes) {
            if self.ty_mentions_self(*param) {
                report_dyn_method_mentions_self(self.session, self.hir, member, method);
                return;
            }
        }
        if ret.is_some_and(|ret| self.ty_mentions_self(ret)) {
            report_dyn_method_mentions_self(self.session, self.hir, member, method);
        }
    }

    fn ty_mentions_self(&self, ty: Ty) -> bool {
        visitor::any_ty(&self.tcx, ty, |tcx, ty| {
            matches!(tcx.kind(ty), TyKind::SelfTy(_))
        })
    }

    fn check_receiver(
        &mut self,
        mode: SelfMode,
        receiver: HirId,
        layers: &[Layer],
        member: Ident,
        method: DefId,
    ) {
        let span = self.hir.expr(receiver).span;
        match mode {
            // `any self` accepts every receiver shape. That is its entire purpose as a mode.
            SelfMode::Any => {}
            SelfMode::Move => {
                // Moving the pointee out of an owned `iso` is fine; moving through anything
                // else, such as a reference to the pointer, is not.
                let moves_owned_pointer = layers.iter().all(|layer| matches!(layer, Layer::Iso));
                if !layers.is_empty() && !moves_owned_pointer {
                    report_receiver_mode(self.session, self.hir, member, mode, span, method);
                } else if let ExprKind::Unary {
                    op: UnaryOp::Deref,
                    operand,
                } = self.hir.expr(receiver).kind
                {
                    self.check_deref_as(receiver, operand, span, DerefTarget::Value);
                }
            }
            SelfMode::Immutable => {
                if layers.is_empty() && !self.is_place_expr(receiver) {
                    report_receiver_not_a_place(self.session, self.hir, member, mode, span, method);
                }
            }
            SelfMode::Mutable => {
                if layers
                    .iter()
                    .any(|layer| matches!(layer, Layer::Ref(Mutability::Immutable)))
                {
                    report_receiver_mode(self.session, self.hir, member, mode, span, method);
                } else if layers.is_empty() && !self.is_place_expr(receiver) {
                    report_receiver_not_a_place(self.session, self.hir, member, mode, span, method);
                }
            }
        }
    }

    pub(crate) fn is_place_expr(&self, id: HirId) -> bool {
        match &self.hir.expr(id).kind {
            ExprKind::Path(_)
            | ExprKind::Unary {
                op: UnaryOp::Deref, ..
            } => true,
            ExprKind::Index { base, .. } => self.is_place_expr((*base).into()),
            // `point.x` reaches into a place, but `Shape.empty` builds a fresh value that lives
            // nowhere yet, and `make().x` reaches into a temporary, so only a base that is
            // itself a place and names a value makes this access a place.
            ExprKind::Access {
                base,
                args: AccessArgs::None,
                ..
            } => !self.hir.names_a_type((*base).into()) && self.is_place_expr((*base).into()),
            _ => false,
        }
    }

    // -----------------------------------------------------------------
    // Fields
    // -----------------------------------------------------------------

    fn check_field(&mut self, base: HirId, member: Ident) -> Ty {
        let owner = base.owner;
        let base_ty = self.check_ty_as_place(base);

        if matches!(self.tcx.kind(base_ty), TyKind::Var(_)) {
            report_receiver_type_unknown(self.session, member, self.hir.expr(base).span);
            return self.tcx.error();
        }
        if matches!(self.tcx.kind(base_ty), TyKind::Error) {
            return self.tcx.error();
        }

        // A field is reached through references exactly as a method is.
        let (base_ty, _adjustment) = self.peel_receiver(base_ty);

        if let TyKind::Tuple(elems) = self.tcx.kind(base_ty).clone() {
            return self.check_tuple_field(&elems, member, base_ty);
        }

        if let Some(ty) = self.field_ty(base_ty, owner, member) {
            return ty;
        }

        if self
            .method_candidates(base_ty, member.text, owner)
            .is_empty()
        {
            report_no_field(self.display_cx(), member, base_ty);
        } else {
            report_field_is_a_method(self.display_cx(), member, base_ty);
        }
        self.tcx.error()
    }

    /// Checks a tuple index access, such as `t.0` on `t: (i32, bool)`. `member`'s text is the
    /// digits written after the `.`, parsed here rather than at the call site so an
    /// out-of-range or malformed index reports through the same diagnostic a named field would.
    fn check_tuple_field(&mut self, elems: &[Ty], member: Ident, base_ty: Ty) -> Ty {
        let index = self.session.resolve(member.text).parse::<usize>().ok();
        match index.and_then(|index| elems.get(index)) {
            Some(&ty) => ty,
            None => {
                report_no_field(self.display_cx(), member, base_ty);
                self.tcx.error()
            }
        }
    }

    fn field_ty(&mut self, base: Ty, owner: DefId, member: Ident) -> Option<Ty> {
        let (def, subst) = self.adt_and_generic_substs(base)?;
        let OwnerNode::Struct(struct_) = self.hir.def(def) else {
            return None;
        };

        let field = struct_
            .fields
            .clone()
            .into_iter()
            .find(|&id| self.hir.field(id).name.text == member.text)?;

        let visibility = self.hir.field(field).visibility;
        if !self.is_visible_from(self.hir.module_of(def), owner, visibility) {
            report_private_field(self.session, member);
        }

        let declared = self
            .results
            .types
            .ty(field)
            .expect("collect_fields records every field's declared type");
        Some(self.subst_ty(declared, &subst))
    }

    // -----------------------------------------------------------------
    // Argument lists
    // -----------------------------------------------------------------

    fn check_args(&mut self, expected: &[Ty], args: &[ExprId], name: &str, span: SrcSpan) {
        if args.len() != expected.len() {
            report_call_arg_count(self.session, name, args.len(), expected.len(), span);
        }

        for (index, &arg) in args.iter().enumerate() {
            let Some(&want) = expected.get(index) else {
                self.check_ty(arg);
                continue;
            };

            // Each argument is unified before the next one is checked, so an argument can take
            // its type from a generic parameter an earlier argument has already pinned down.
            let mut expected_arg = want;
            while let TyKind::Any(inner) = *self.tcx.kind(expected_arg) {
                expected_arg = inner;
            }
            let got = self.check_ty_expecting(arg, Some(expected_arg));

            if let Err(err) = self.unify_allowing_any(want, got)
                && !self.coerce_unsize(want, got, arg)
            {
                let span = self.hir.expr(arg).span;
                report_call_arg_mismatch(self.display_cx(), err, span);
            }
        }
    }

    fn check_unresolved_call_args(&mut self, args: &[ExprId]) -> Ty {
        for &arg in args {
            self.check_ty(arg);
        }
        self.tcx.error()
    }
}

/// Keeps the first candidate for each method, so a method reachable through several routes is
/// offered once.
fn deduplicate_candidates(candidates: Vec<Candidate>) -> Vec<Candidate> {
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|candidate| seen.insert(candidate.method))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hir::Hir;
    use crate::testing::{
        TypeckStage, checker_through, find_return, first_impl_method, lower_to_hir,
        typeck_src as check,
    };

    fn collected<'hir>(hir: &'hir Hir) -> Typeck<'hir> {
        let checker = checker_through(hir, TypeckStage::Index);
        crate::testing::clear_diagnostics();
        checker
    }

    fn named(checker: &Typeck<'_>, name: &str) -> DefId {
        crate::testing::named_def(checker.hir, name)
    }

    fn trait_of(candidate: &Candidate) -> DefId {
        match candidate.source {
            CandidateSource::Trait(def) => def,
            CandidateSource::Inherent => panic!("this candidate is inherent"),
        }
    }

    #[test]
    fn an_inherent_block_offers_the_methods_it_defines() {
        let hir = lower_to_hir(
            "struct Foo {}
             impl Foo { fun show(&self) {} }",
        );
        let mut checker = collected(&hir);
        let (foo, root) = (named(&checker, "Foo"), hir.root_id());
        let foo_ty = checker.tcx.mk_adt(foo, vec![]);

        let candidates = checker.method_candidates(foo_ty, crate::testing::intern("show"), root);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].source, CandidateSource::Inherent);

        assert!(
            checker
                .method_candidates(foo_ty, crate::testing::intern("other"), root)
                .is_empty(),
            "a name the block does not define is not offered"
        );
    }

    #[test]
    fn a_trait_impl_offers_what_the_trait_declares() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             struct Foo {}
             impl Foo with Show { fun show(&self) {} }",
        );
        let mut checker = collected(&hir);
        let (foo, show, root) = (
            named(&checker, "Foo"),
            named(&checker, "Show"),
            hir.root_id(),
        );
        let foo_ty = checker.tcx.mk_adt(foo, vec![]);

        let candidates = checker.method_candidates(foo_ty, crate::testing::intern("show"), root);
        assert_eq!(candidates.len(), 1);
        assert_eq!(trait_of(&candidates[0]), show);
    }

    #[test]
    fn a_defaulted_method_is_offered_by_an_impl_that_does_not_write_it() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self) {} }
             struct Foo {}
             impl Foo with Show {}",
        );
        let mut checker = collected(&hir);
        let (foo, show, root) = (
            named(&checker, "Foo"),
            named(&checker, "Show"),
            hir.root_id(),
        );
        let foo_ty = checker.tcx.mk_adt(foo, vec![]);

        let candidates = checker.method_candidates(foo_ty, crate::testing::intern("show"), root);
        assert_eq!(candidates.len(), 1);
        let declared = hir.trait_(show);
        assert_eq!(candidates[0].method, declared.functions[0]);
    }

    #[test]
    fn a_bound_in_scope_offers_its_traits_methods_on_a_parameter() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             fun f<T: Show>(x: T) {}",
        );
        let mut checker = collected(&hir);
        let (f, show) = (named(&checker, "f"), named(&checker, "Show"));
        let function = hir.function(f);
        let t = checker.tcx.mk_generic(function.generics[0]);

        let candidates = checker.method_candidates(t, crate::testing::intern("show"), f);
        assert_eq!(candidates.len(), 1);
        assert_eq!(trait_of(&candidates[0]), show);
    }

    #[test]
    fn a_bound_on_another_parameter_is_not_offered() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             fun f<T, U: Show>(x: T) {}",
        );
        let mut checker = collected(&hir);
        let f = named(&checker, "f");
        let function = hir.function(f);
        let t = checker.tcx.mk_generic(function.generics[0]);

        assert!(
            checker
                .method_candidates(t, crate::testing::intern("show"), f)
                .is_empty()
        );
    }

    #[test]
    fn a_dyn_receiver_offers_exactly_its_traits_methods() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             trait Other { fun other(&self); }",
        );
        let mut checker = collected(&hir);
        let (show, root) = (named(&checker, "Show"), hir.root_id());
        let dyn_show = checker.tcx.mk_dyn(show, vec![]);

        let candidates = checker.method_candidates(dyn_show, crate::testing::intern("show"), root);
        assert_eq!(candidates.len(), 1);
        assert_eq!(trait_of(&candidates[0]), show);

        assert!(
            checker
                .method_candidates(dyn_show, crate::testing::intern("other"), root)
                .is_empty(),
            "a `dyn` offers the methods of the trait it names and no others"
        );
    }

    #[test]
    fn an_impl_whose_header_does_not_match_is_not_a_candidate() {
        let hir = lower_to_hir(
            "struct Wrap<T> { inner: T }
             struct Foo {}
             struct Bar {}
             impl Wrap<Foo> { fun show(&self) {} }",
        );
        let mut checker = collected(&hir);
        let (wrap, foo, bar, root) = (
            named(&checker, "Wrap"),
            named(&checker, "Foo"),
            named(&checker, "Bar"),
            hir.root_id(),
        );
        let (foo_ty, bar_ty) = (
            checker.tcx.mk_adt(foo, vec![]),
            checker.tcx.mk_adt(bar, vec![]),
        );
        let (wrap_foo, wrap_bar) = (
            checker.tcx.mk_adt(wrap, vec![foo_ty]),
            checker.tcx.mk_adt(wrap, vec![bar_ty]),
        );

        assert_eq!(
            checker
                .method_candidates(wrap_foo, crate::testing::intern("show"), root)
                .len(),
            1
        );
        assert!(
            checker
                .method_candidates(wrap_bar, crate::testing::intern("show"), root)
                .is_empty()
        );
    }

    #[test]
    fn the_same_method_reached_twice_is_one_candidate() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             fun f<T: Show + Show>(x: T) {}",
        );
        let mut checker = collected(&hir);
        let f = named(&checker, "f");
        let function = hir.function(f);
        let t = checker.tcx.mk_generic(function.generics[0]);

        assert_eq!(
            checker
                .method_candidates(t, crate::testing::intern("show"), f)
                .len(),
            1
        );
    }

    fn method_of(checker: &Typeck<'_>, owner: DefId, name: &str) -> DefId {
        checker
            .hir
            .def_ids()
            .find(|&id| {
                checker.hir.parent(id) == Some(owner)
                    && matches!(
                        checker.hir.def(id),
                        OwnerNode::Function(f) if crate::testing::resolve(f.name.text) == name
                    )
            })
            .unwrap_or_else(|| panic!("no method named {name:?}"))
    }

    fn impl_method(checker: &Typeck<'_>, name: &str) -> DefId {
        let block = crate::testing::first_impl_block(checker.hir);
        method_of(checker, block, name)
    }

    fn fixture_candidate(source: CandidateSource, method: DefId, self_ty: Ty) -> Candidate {
        Candidate {
            method,
            source,
            self_ty,
            subst: HashMap::new(),
            trait_args: Vec::new(),
            impl_block_origin: None,
        }
    }

    #[test]
    fn an_inherent_candidate_wins_over_a_trait_one() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             struct Foo {}
             impl Foo { fun show(&self) {} }",
        );
        let mut checker = collected(&hir);
        let (foo, show) = (named(&checker, "Foo"), named(&checker, "Show"));
        let inherent = impl_method(&checker, "show");
        let foo_ty = checker.tcx.mk_adt(foo, vec![]);
        let member = Ident {
            text: crate::testing::intern("show"),
            span: SrcSpan::new(0, 0),
        };

        let candidates = [
            fixture_candidate(
                CandidateSource::Trait(show),
                method_of(&checker, show, "show"),
                foo_ty,
            ),
            fixture_candidate(CandidateSource::Inherent, inherent, foo_ty),
        ];
        let picked = checker
            .select_candidate(&candidates, member)
            .expect("one candidate wins");
        assert_eq!(picked.source, CandidateSource::Inherent);
        assert!(crate::testing::diagnostics().is_empty());
    }

    #[test]
    fn a_single_trait_candidate_is_picked() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             struct Foo {}",
        );
        let mut checker = collected(&hir);
        let (foo, show) = (named(&checker, "Foo"), named(&checker, "Show"));
        let foo_ty = checker.tcx.mk_adt(foo, vec![]);
        let member = Ident {
            text: crate::testing::intern("show"),
            span: SrcSpan::new(0, 0),
        };

        let candidates = [fixture_candidate(
            CandidateSource::Trait(show),
            method_of(&checker, show, "show"),
            foo_ty,
        )];
        assert!(checker.select_candidate(&candidates, member).is_some());
        assert!(crate::testing::diagnostics().is_empty());
    }

    #[test]
    fn two_trait_candidates_are_an_ambiguity_naming_both() {
        let hir = lower_to_hir(
            "trait A { fun size(&self); }
             trait B { fun size(&self); }
             struct Foo {}",
        );
        let mut checker = collected(&hir);
        let (foo, a, b) = (
            named(&checker, "Foo"),
            named(&checker, "A"),
            named(&checker, "B"),
        );
        let foo_ty = checker.tcx.mk_adt(foo, vec![]);
        let member = Ident {
            text: crate::testing::intern("size"),
            span: SrcSpan::new(0, 0),
        };

        let candidates = [
            fixture_candidate(
                CandidateSource::Trait(a),
                method_of(&checker, a, "size"),
                foo_ty,
            ),
            fixture_candidate(
                CandidateSource::Trait(b),
                method_of(&checker, b, "size"),
                foo_ty,
            ),
        ];
        assert!(checker.select_candidate(&candidates, member).is_none());
        assert_eq!(
            crate::testing::diagnostics()
                .into_iter()
                .map(|diagnostic| diagnostic.message)
                .collect::<Vec<_>>(),
            ["ambiguous method call: `size` is declared by more than one trait in scope: `A`, `B`"]
        );
    }

    const CONDITIONAL: &str = "trait Show { fun show(&self); }
         struct Foo {}
         struct Bare {}
         struct Wrap<T> { inner: T }
         impl Foo with Show { fun show(&self) {} }
         impl<T: Show> Wrap<T> with Show { fun show(&self) {} }
         impl<T: Show> Wrap<T> { fun get(&self) {} }";

    #[test]
    fn a_conditional_impls_method_is_available_when_the_bound_holds() {
        assert!(
            check(&format!(
                "{CONDITIONAL} fun f(x: Wrap<Foo>) {{ x.show(); }}"
            ))
            .is_empty()
        );
    }

    #[test]
    fn a_conditional_impls_method_is_not_available_when_the_bound_fails() {
        assert_eq!(
            check(&format!(
                "{CONDITIONAL} fun f(x: Wrap<Bare>) {{ x.show(); }}"
            )),
            ["the trait bound `Bare: Show` is not satisfied"]
        );
    }

    #[test]
    fn a_conditional_inherent_blocks_method_is_not_available_when_the_bound_fails() {
        assert_eq!(
            check(&format!(
                "{CONDITIONAL} fun f(x: Wrap<Bare>) {{ x.get(); }}"
            )),
            ["the trait bound `Bare: Show` is not satisfied"]
        );
    }

    #[test]
    fn a_conditional_impls_bound_is_discharged_from_the_callers_own_bounds() {
        assert!(
            check(&format!(
                "{CONDITIONAL} fun f<U: Show>(x: Wrap<U>) {{ x.show(); }}"
            ))
            .is_empty()
        );
        assert_eq!(
            check(&format!(
                "{CONDITIONAL} fun f<U>(x: Wrap<U>) {{ x.show(); }}"
            )),
            ["the trait bound `U: Show` is not satisfied"]
        );
    }

    #[test]
    fn a_method_inherited_through_a_conditional_impl_needs_the_blocks_bound_too() {
        assert_eq!(
            check(
                "trait Show { fun show(&self) {} }
                 struct Bare {}
                 struct Wrap<T> { inner: T }
                 impl<T: Show> Wrap<T> with Show {}
                 fun f(x: Wrap<Bare>) { x.show(); }"
            ),
            ["the trait bound `Bare: Show` is not satisfied"]
        );
    }

    #[test]
    fn an_inherent_method_call_checks() {
        assert!(
            check(
                "struct Foo {}
                 impl Foo { fun show(&self) {} }
                 fun f(x: Foo) { x.show(); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_trait_method_call_checks() {
        assert!(
            check(
                "trait Show { fun show(&self); }
                 struct Foo {}
                 impl Foo with Show { fun show(&self) {} }
                 fun f(x: Foo) { x.show(); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_method_reached_through_a_bound_checks() {
        assert!(
            check(
                "trait Show { fun show(&self); }
                 fun f<T: Show>(x: T) { x.show(); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_method_on_a_parameter_with_no_bound_is_not_found() {
        assert_eq!(
            check(
                "trait Show { fun show(&self); }
                 fun f<T>(x: T) { x.show(); }"
            ),
            ["no method `show` on `T`"]
        );
    }

    #[test]
    fn a_default_body_may_call_another_method_of_its_own_trait() {
        assert!(
            check("trait Show { fun show(&self); fun show_twice(&self) { self.show(); } }")
                .is_empty()
        );
    }

    #[test]
    fn a_method_on_a_dyn_receiver_checks() {
        assert!(
            check(
                "trait Show { fun show(&self); }
                 fun f(x: &dyn Show) { x.show(); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn an_inherent_method_beats_a_trait_method_of_the_same_name() {
        assert_eq!(
            check(
                "trait Show { fun show(&self) -> bool; }
                 struct Foo {}
                 impl Foo with Show { fun show(&self) -> bool { return true; } }
                 impl Foo { fun show(&self) -> i32 { return 0; } }
                 fun f(x: Foo) -> i32 { return x.show(); }"
            ),
            ["the method `show` is defined more than once for type `Foo`"]
        );
    }

    #[test]
    fn a_method_declared_by_two_bounds_is_ambiguous() {
        assert_eq!(
            check(
                "trait A { fun size(&self); }
                 trait B { fun size(&self); }
                 fun f<T: A + B>(x: T) { x.size(); }"
            ),
            ["ambiguous method call: `size` is declared by more than one trait in scope: `A`, `B`"]
        );
    }

    #[test]
    fn an_unknown_method_is_reported() {
        assert_eq!(
            check(
                "struct Foo {}
                 impl Foo { fun show(&self) {} }
                 fun f(x: Foo) { x.nope(); }"
            ),
            ["no method `nope` on `Foo`"]
        );
    }

    #[test]
    fn a_field_access_checks_to_the_fields_type() {
        assert!(
            check(
                "struct Foo { count: i32 }
                 fun f(x: Foo) -> i32 { return x.count; }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_generic_structs_field_is_read_through_its_arguments() {
        assert_eq!(
            check(
                "struct Wrap<T> { inner: T }
                 fun f(x: Wrap<i32>) -> bool { return x.inner; }"
            ),
            ["mismatched types: expected `bool`, found `i32`"]
        );
    }

    #[test]
    fn a_tuple_index_access_checks_to_the_elements_type() {
        assert_eq!(
            check("fun f(t: (i32, bool)) -> bool { return t.0; }"),
            ["mismatched types: expected `bool`, found `i32`"]
        );
        assert!(check("fun f(t: (i32, bool)) -> i32 { return t.0; }").is_empty());
        assert!(check("fun f(t: (i32, bool)) -> bool { return t.1; }").is_empty());
    }

    #[test]
    fn a_chained_tuple_index_access_checks() {
        assert!(check("fun f(t: ((i32, bool), i32)) -> i32 { return t.0.0; }").is_empty());
        assert!(check("fun f(t: ((i32, bool), i32)) -> bool { return t.0.1; }").is_empty());
    }

    #[test]
    fn a_triple_chained_tuple_index_access_checks() {
        assert!(check("fun f(t: (i32, (bool, (i32, i32)))) -> i32 { return t.1.1.0; }").is_empty());
        assert_eq!(
            check("fun f(t: (i32, (bool, (i32, i32)))) -> bool { return t.1.1.0; }"),
            ["mismatched types: expected `bool`, found `i32`"]
        );
    }

    #[test]
    fn an_out_of_range_tuple_index_is_reported() {
        assert_eq!(
            check("fun f(t: (i32, bool)) -> i32 { return t.2; }"),
            ["no field `2` on `(i32, bool)`"]
        );
    }

    #[test]
    fn an_unknown_field_is_reported() {
        assert_eq!(
            check(
                "struct Foo { count: i32 }
                 fun f(x: Foo) -> i32 { return x.nope; }"
            ),
            ["no field `nope` on `Foo`"]
        );
    }

    #[test]
    fn naming_a_method_without_calling_it_says_so() {
        assert_eq!(
            check(
                "struct Foo {}
                 impl Foo { fun show(&self) {} }
                 fun f(x: Foo) { x.show; }"
            ),
            ["no field `show` on `Foo`; there is a method `show`"]
        );
    }

    #[test]
    fn a_private_field_cannot_be_read_from_another_module() {
        assert_eq!(
            crate::testing::typeck_src_files(&[
                "module math; public struct Foo { count: i32 }",
                "module app;
                 import math::Foo;
                 fun f(x: Foo) -> i32 { return x.count; }",
            ]),
            ["field `count` is private"]
        );
    }

    #[test]
    fn a_public_field_can_be_read_from_another_module() {
        assert!(
            crate::testing::typeck_src_files(&[
                "module math; public struct Foo { public count: i32 }",
                "module app;
                 import math::Foo;
                 fun f(x: Foo) -> i32 { return x.count; }",
            ])
            .is_empty()
        );
    }

    #[test]
    fn field_privacy_follows_the_declaring_modules_full_descendant_chain() {
        assert!(
            crate::testing::typeck_src_files(&[
                "module math; public struct Foo { count: i32 }",
                "module math::inner::deeper;
                 import math::Foo;
                 fun f(x: Foo) -> i32 { return x.count; }",
            ])
            .is_empty(),
            "a descendant module, however deep, should see the private field"
        );

        assert_eq!(
            crate::testing::typeck_src_files(&[
                "module math; public struct Foo { count: i32 }",
                "module other;
                 import math::Foo;
                 fun f(x: Foo) -> i32 { return x.count; }",
            ]),
            ["field `count` is private"],
            "an unrelated sibling module should not see the private field"
        );

        assert_eq!(
            crate::testing::typeck_src_files(&[
                "module math::inner; public struct Foo { count: i32 }",
                "module math;
                 import math::inner::Foo;
                 fun f(x: Foo) -> i32 { return x.count; }",
            ]),
            ["field `count` is private"],
            "a parent module should not see a descendant's private field"
        );
    }

    #[test]
    fn field_privacy_is_checked_through_autoderef_and_generic_substitution() {
        assert_eq!(
            crate::testing::typeck_src_files(&[
                "module lib; public struct Wrap<T> { inner: T, public tag: T }",
                "module app;
                 import lib::Wrap;
                 fun f(x: &Wrap<i32>) -> i32 { return x.inner; }",
            ]),
            ["field `inner` is private"]
        );
        assert!(
            crate::testing::typeck_src_files(&[
                "module lib; public struct Wrap<T> { inner: T, public tag: T }",
                "module app;
                 import lib::Wrap;
                 fun f(x: &Wrap<i32>) -> i32 { return x.tag; }",
            ])
            .is_empty()
        );
    }

    #[test]
    fn an_impl_blocks_method_reads_a_private_field_only_from_the_declaring_module() {
        assert!(
            crate::testing::typeck_src_files(&["module math;
                 public struct Foo { count: i32 }
                 impl Foo { fun get(&self) -> i32 { return self.count; } }",])
            .is_empty()
        );

        assert_eq!(
            crate::testing::typeck_src_files(&[
                "module math; public struct Foo { count: i32 }",
                "module app;
                 import math::Foo;
                 impl Foo { fun get(&self) -> i32 { return self.count; } }",
            ]),
            ["field `count` is private"]
        );
    }

    #[test]
    fn a_reference_receiver_reaches_a_ref_self_method() {
        assert!(
            check(
                "struct Foo {}
                 impl Foo { fun show(&self) {} }
                 fun f(x: &Foo) { x.show(); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_value_receiver_is_autoreffed_for_a_ref_self_method() {
        assert!(
            check(
                "struct Foo {}
                 impl Foo { fun show(&self) {} }
                 fun f(x: Foo) { x.show(); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_mut_ref_receiver_reaches_a_mut_self_method() {
        assert!(
            check(
                "struct Foo {}
                 impl Foo { fun bump(&mut self) {} }
                 fun f(x: &mut Foo) { x.bump(); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_shared_reference_cannot_reach_a_mut_self_method() {
        assert_eq!(
            check(
                "struct Foo {}
                 impl Foo { fun bump(&mut self) {} }
                 fun f(x: &Foo) { x.bump(); }"
            ),
            ["`bump` takes `&mut self`, which this receiver cannot provide"]
        );
    }

    #[test]
    fn a_value_receiver_reaches_a_by_value_self_method() {
        assert!(
            check(
                "struct Foo {}
                 impl Foo { fun consume(self) {} }
                 fun f(x: Foo) { x.consume(); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_reference_cannot_reach_a_by_value_self_method() {
        assert_eq!(
            check(
                "struct Foo {}
                 impl Foo { fun consume(self) {} }
                 fun f(x: &Foo) { x.consume(); }"
            ),
            ["`consume` takes `self`, which this receiver cannot provide"]
        );
    }

    #[test]
    fn an_any_self_method_accepts_every_receiver() {
        assert!(
            check(
                "struct Foo {}
                 impl Foo { fun peek(any self) {} }
                 fun f(a: Foo, b: &Foo, c: &mut Foo) { a.peek(); b.peek(); c.peek(); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_temporary_receiver_cannot_be_autoreffed() {
        assert_eq!(
            check(
                "struct Foo {}
                 impl Foo { fun show(&self) {} fun make() -> Foo { return Foo {}; } }
                 fun make() -> Foo { return Foo {}; }
                 fun f() { make().show(); }"
            ),
            ["`show` takes `&self`, and this receiver is a temporary"]
        );
    }

    #[test]
    fn too_many_arguments_are_reported() {
        assert_eq!(
            check(
                "struct Foo {}
                 impl Foo { fun take(&self, n: i32) {} }
                 fun f(x: Foo) { x.take(1, 2); }"
            ),
            ["`take` takes 1 argument but 2 were supplied"]
        );
    }

    #[test]
    fn an_argument_of_the_wrong_type_is_reported() {
        assert_eq!(
            check(
                "struct Foo {}
                 impl Foo { fun take(&self, n: i32) {} }
                 fun f(x: Foo) { x.take(true); }"
            ),
            ["mismatched types: expected `i32`, found `bool`"]
        );
    }

    #[test]
    fn a_methods_return_type_is_read_through_the_impls_arguments() {
        assert_eq!(
            check(
                "struct Wrap<T> { inner: T }
                 impl<T> Wrap<T> { fun get(&self) -> T { return self.inner; } }
                 fun f(x: Wrap<i32>) -> bool { return x.get(); }"
            ),
            ["mismatched types: expected `bool`, found `i32`"]
        );
    }

    #[test]
    fn a_call_to_a_free_function_checks_its_arguments() {
        assert_eq!(
            check(
                "fun g(n: i32) {}
                 fun f() { g(true); }"
            ),
            ["mismatched types: expected `i32`, found `bool`"]
        );
    }

    #[test]
    fn a_call_with_the_wrong_number_of_arguments_is_reported() {
        assert_eq!(
            check(
                "fun g(n: i32) {}
                 fun f() { g(); }"
            ),
            ["this call takes 1 argument but 0 were supplied"]
        );
    }

    #[test]
    fn a_call_to_a_generic_callee_checks_the_callees_bounds() {
        assert_eq!(
            check(
                "trait Show { fun show(&self); }
                 struct Bare {}
                 fun g<T: Show>(x: T) {}
                 fun f(y: Bare) { g(y); }"
            ),
            ["the trait bound `Bare: Show` is not satisfied"]
        );
    }

    #[test]
    fn a_call_to_a_generic_callee_whose_bound_holds_checks() {
        assert!(
            check(
                "trait Show { fun show(&self); }
                 struct Foo {}
                 impl Foo with Show { fun show(&self) {} }
                 fun g<T: Show>(x: T) {}
                 fun f(y: Foo) { g(y); }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_concrete_impl_is_found_once_the_receivers_literals_default() {
        assert_eq!(
            check(
                "struct Pair<A, B> { first: A, second: B }
                 impl Pair<i32, i32> { fun sum(&self) -> i32 { return 1; } }
                 fun f() { let p = Pair { first: 4, second: 6 }; let n = p.sum(); }"
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_pending_call_uses_the_type_the_body_pins_the_receiver_to() {
        assert_eq!(
            check(
                "struct Pair<A, B> { first: A, second: B }
                 impl Pair<i32, i32> { fun sum(&self) -> i32 { return 1; } }
                 fun f() { let p = Pair { first: 4, second: 6 };
                           let n = p.sum();
                           let q: Pair<i32, i32> = p; }"
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            check(
                "struct Pair<A, B> { first: A, second: B }
                 impl Pair<i32, i32> { fun sum(&self) -> i32 { return 1; } }
                 fun f() { let p = Pair { first: 4, second: 6 };
                           let n = p.sum();
                           let q: Pair<i64, i64> = p; }"
            ),
            ["no method `sum` on `Pair<i64, i64>`"]
        );
    }

    #[test]
    fn a_call_left_pending_while_resolving_another_is_still_resolved() {
        assert_eq!(
            check(
                "struct Box<T> { v: T }
                 impl Box<i32> {
                     fun get(&self) -> i32 { return 1; }
                     fun twice(&self, k: i32) -> i32 { return k; }
                 }
                 fun f() { let a = Box { v: 1 }; let b = Box { v: 2 };
                           let n = a.twice(b.get()); }"
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_receiver_that_is_a_pending_calls_result_is_resolved_after_it() {
        assert_eq!(
            check(
                "struct Box<T> { v: T }
                 impl Box<i32> {
                     fun me(&self) -> Box<i32> { return Box { v: 1 }; }
                     fun get(&self) -> i32 { return self.v; }
                 }
                 fun f() { let a = Box { v: 1 }; let t = a.me(); let n = t.get(); }"
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_unresolved_receiver_is_reported() {
        assert_eq!(
            check(
                "struct Foo {}
                 impl Foo { fun show(&self) {} }
                 fun f() { let g = |x| { x.show(); }; }"
            ),
            [
                "type annotations needed: the type of the value `show` is reached on is still \
                 unknown"
            ]
        );
    }

    #[test]
    fn a_literal_receiver_is_answered_at_its_defaulted_type() {
        assert_eq!(
            check(
                "struct Foo {}
                 impl Foo { fun show(&self) {} }
                 fun f() { let x = 1; x.show(); }"
            ),
            ["no method `show` on `i32`"]
        );
    }

    #[test]
    fn any_self_accepts_every_receiver_shape() {
        assert!(
            check(
                "struct Foo {}
                 impl Foo { fun show(any self) {} }
                 fun f(a: Foo, b: &Foo, c: &mut Foo, d: any Foo) {
                     a.show();
                     b.show();
                     c.show();
                     d.show();
                 }"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_methods_own_generic_parameter_is_inferred_from_its_argument() {
        assert!(
            check(
                "struct Box_ {}
                 impl Box_ { fun identity<T>(&self, x: T) -> T { return x; } }
                 fun f(b: Box_, n: i32) -> i32 { return b.identity(n); }"
            )
            .is_empty()
        );
        assert_eq!(
            check(
                "struct Box_ {}
                 impl Box_ { fun identity<T>(&self, x: T) -> T { return x; } }
                 fun f(b: Box_, n: i32) -> bool { return b.identity(n); }"
            ),
            ["mismatched types: expected `bool`, found `i32`"]
        );
    }

    #[test]
    fn indexing_a_generic_type_reads_v_through_the_receivers_own_arguments() {
        assert!(
            check(
                "module core::ops;

                 public trait Index<K, V> { fun index(&self, key: K) -> &V; }

                 struct Map<V> { value: V }

                 impl<V> Map<V> with Index<i32, V> {
                     fun index(&self, key: i32) -> &V { return &self.value; }
                 }

                 fun f(m: Map<bool>) -> &bool { return m[0]; }"
            )
            .is_empty()
        );
        assert_eq!(
            check(
                "module core::ops;

                 public trait Index<K, V> { fun index(&self, key: K) -> &V; }

                 struct Map<V> { value: V }

                 impl<V> Map<V> with Index<i32, V> {
                     fun index(&self, key: i32) -> &V { return &self.value; }
                 }

                 fun f(m: Map<bool>) -> &i32 { return m[0]; }"
            ),
            ["mismatched types: expected `&i32`, found `&bool`"]
        );
    }

    #[test]
    fn a_free_call_records_its_callee_and_instantiation() {
        let hir = lower_to_hir(
            "fun largest<T>(a: T, b: T) -> T { return a; }
             fun main() -> i32 { return largest(1, 2); }",
        );
        crate::testing::clear_diagnostics();
        let checked = crate::typeck::check(crate::testing::session(), &hir);

        let largest = named(&collected(&hir), "largest");
        let main = named(&collected(&hir), "main");
        let (_, call_id) = find_return(&hir, main);

        let resolved = checked
            .types
            .call(call_id)
            .expect("a call to a resolved free function is recorded");
        assert_eq!(resolved.def, largest);
        assert_eq!(resolved.arguments.function().len(), 1);
        assert!(matches!(
            checked.tcx.kind(resolved.arguments.function()[0]),
            TyKind::Primitive(_)
        ));
    }

    #[test]
    fn a_method_call_records_its_callee() {
        let hir = lower_to_hir(
            "struct Foo {}
             impl Foo { fun show(&self) -> i32 { return 0; } }
             fun main() -> i32 { let f = Foo {}; return f.show(); }",
        );
        crate::testing::clear_diagnostics();
        let checked = crate::typeck::check(crate::testing::session(), &hir);

        let main = named(&collected(&hir), "main");
        let show = first_impl_method(&hir);
        let (_, call_id) = find_return(&hir, main);

        let resolved = checked
            .types
            .call(call_id)
            .expect("a method call is recorded");
        assert_eq!(resolved.def, show);
        assert!(resolved.arguments.function().is_empty());
    }

    #[test]
    fn an_any_parameter_accepts_a_plain_owned_argument() {
        use crate::testing::typeck_accepts;

        typeck_accepts(
            "fun min(x: any i32, y: any i32) -> any i32 {
                 return if x < y { x } else { y };
             }
             fun f() {
                 let a = 1;
                 let b = 2;
                 min(a, b);
             }",
        );
    }

    #[test]
    fn an_any_return_accepts_a_plain_owned_return_expression() {
        use crate::testing::typeck_accepts;

        typeck_accepts("fun make(x: any i32) -> any i32 { return x; }");
    }

    #[test]
    fn an_any_parameter_still_rejects_a_mismatched_base_type() {
        use crate::testing::typeck_rejects;

        typeck_rejects(
            "fun min(x: any i32, y: any i32) -> any i32 {
                 return if x < y { x } else { y };
             }
             fun f() {
                 let b = 2;
                 min(true, b);
             }",
            "mismatched types",
        );
    }

    #[test]
    fn a_primitive_impl_blocks_method_is_callable_on_the_primitive() {
        use crate::testing::typeck_accepts;

        typeck_accepts(
            "impl i32 { fun double(&self) -> i32 { return 0; } }
             fun f(x: i32) -> i32 { return x.double(); }",
        );
    }

    #[test]
    fn a_tuple_impl_blocks_method_is_callable_on_the_tuple() {
        use crate::testing::typeck_accepts;

        typeck_accepts(
            "impl (i32, i32) { fun first(&self) -> i32 { return 0; } }
             fun f(x: (i32, i32)) -> i32 { return x.first(); }",
        );
    }
}

#[cfg(test)]
mod impl_args_tests {
    use crate::nameres::PrimTy;
    use crate::testing::{first_impl_method, typecheck_only};
    use crate::typeck::ty::TyKind;

    #[test]
    fn a_generic_impl_method_call_records_the_block_arguments() {
        let (hir, tcx, types) = typecheck_only(
            "struct Wrap<T> { public value: T }\n\
             impl<T> Wrap<T> { fun get(self) -> T { return self.value; } }\n\
             fun main() { let w: Wrap<i32> = Wrap { value: 1 }; let n = w.get(); }",
        );
        let method = first_impl_method(&hir);
        let (_, call) = types
            .calls_iter()
            .find(|(_, call)| call.def == method)
            .expect("the call to `get` resolves to the impl method");
        assert_eq!(call.arguments.implementation().len(), 1);
        assert!(matches!(
            tcx.kind(call.arguments.implementation()[0]),
            TyKind::Primitive(PrimTy::I32)
        ));
        assert!(call.self_ty.is_some());
        assert_eq!(call.all_args().len(), 1);
    }
}
