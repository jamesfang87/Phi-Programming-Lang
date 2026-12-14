//! Collecting the program's trait knowledge: reading every `impl` header and building the
//! index the rest of type checking looks traits and methods up in.

use std::collections::HashMap;

use crate::ast::{Mutability, SelfMode, Symbol};
use crate::diagnostics::typeck::traits::index::{
    report_attempt_to_implement_with_non_trait, report_impl_any, report_impl_bare_self,
    report_impl_dyn, report_impl_generic, report_impl_trait,
};
use crate::diagnostics::typeck::traits::validity::report_missing_associated_type;
use crate::driver::source::SrcSpan;
use crate::hir::{DefId, Hir, HirId, OwnerNode, Res, TyDef, TyKind as HirTyKind, Type};
use crate::nameres::PrimTy;
use crate::typeck::Typeck;
use crate::typeck::traits::TraitRef;
use crate::typeck::ty::{Ty, TyKind};

/// The kind of type an `impl` block is keyed on, without its arguments: every `Wrap<i32>`
/// and `Wrap<bool>` share the head `Adt(Wrap)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TypeHead {
    Adt(DefId),
    Prim(PrimTy),
    Tuple(usize),
    Array,
    Ref(Mutability),
    Fun(usize),
    Iso,
}

/// Returns a stable order for iterating type heads.
fn sort_key(head: &TypeHead) -> (u8, usize) {
    match *head {
        TypeHead::Adt(def) => (0, def.index()),
        TypeHead::Prim(prim) => (1, prim as usize),
        TypeHead::Tuple(arity) => (2, arity),
        TypeHead::Array => (3, 0),
        TypeHead::Ref(Mutability::Immutable) => (4, 0),
        TypeHead::Ref(Mutability::Mutable) => (4, 1),
        TypeHead::Fun(arity) => (5, arity),
        TypeHead::Iso => (6, 0),
    }
}

/// Every `impl` block, grouped by the type it implements.
#[derive(Default)]
pub struct ImplIndex {
    /// Type -> all the blocks that implement it, in declaration order.
    by_type: HashMap<TypeHead, Vec<DefId>>,

    /// ImplBlock block -> the trait it implements, when it implements one.
    by_block: HashMap<DefId, TraitRef>,
}

impl ImplIndex {
    pub fn new() -> Self {
        ImplIndex::default()
    }

    fn insert(&mut self, head: TypeHead, block: DefId, trait_: Option<TraitRef>) {
        self.by_type.entry(head).or_default().push(block);
        if let Some(trait_) = trait_ {
            self.by_block.insert(block, trait_);
        }
    }

    /// Returns an Option representing which trait `block` (an impl block) implements
    /// If it does not implement a trait, return `None`
    pub fn trait_of(&self, block: DefId) -> Option<&TraitRef> {
        self.by_block.get(&block)
    }

    /// Returns the DefIds of the impl blocks implementing `head`
    pub fn for_type(&self, head: TypeHead) -> &[DefId] {
        self.by_type.get(&head).map_or(&[], Vec::as_slice)
    }

    /// Returns every type head that has at least one block, in a stable order.
    pub fn implemented_types(&self) -> Vec<TypeHead> {
        let mut heads: Vec<TypeHead> = self.by_type.keys().copied().collect();
        heads.sort_unstable_by_key(sort_key);
        heads
    }

    /// Returns every block, in the order its type head sorts.
    pub fn all(&self) -> Vec<DefId> {
        self.implemented_types()
            .into_iter()
            .flat_map(|head| self.for_type(head).to_vec())
            .collect()
    }

    /// Returns every pair of blocks that implement the same type head. Only these pairs can overlap.
    pub fn pairs_per_type(&self) -> Vec<(DefId, DefId)> {
        let mut pairs = Vec::new();
        for head in self.implemented_types() {
            let bucket = self.for_type(head);
            for (index, &first) in bucket.iter().enumerate() {
                pairs.extend(bucket[index + 1..].iter().map(|&second| (first, second)));
            }
        }
        pairs
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.by_type.values().map(Vec::len).sum()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A single `impl` block's header: the type it implements, the trait it implements, and the parameters
/// left open while matching it.
pub struct ImplHeader {
    /// The block itself, which is what a diagnostic about it points at.
    pub def: DefId,

    /// The type the header matches, applied to whatever arguments it wrote.
    pub self_ty: Ty,

    /// The parameters the block declares, which are exactly the ones left open while matching.
    pub generics: Vec<HirId>,

    /// What the block implements, if it implements anything.
    pub trait_: Option<TraitRef>,
}

impl<'hir> Typeck<'hir> {
    // -----------------------------------------------------------------
    // The collect phase
    // -----------------------------------------------------------------

    /// Builds the trait knowledge the rest of type checking reads: for every `impl` block,
    /// which type it implements and which trait it implements, if any.
    pub fn collect_traits(&mut self) {
        let blocks: Vec<DefId> = self.impl_blocks().collect();
        for block in blocks {
            self.index_impl_block(block);
        }
    }

    /// Records one `impl` block in the index, dropping it when the type it names cannot be
    /// implemented.
    fn index_impl_block(&mut self, block: DefId) {
        let Some(head) = self.impl_head(block) else {
            return;
        };
        let trait_ = self.implemented_trait(block);
        self.results.impls.insert(head, block, trait_);
    }

    /// Returns every `impl` block in the program.
    fn impl_blocks(&self) -> impl Iterator<Item = DefId> + '_ {
        let hir = self.hir;
        hir.def_ids()
            .filter(|&def| matches!(hir.def(def), OwnerNode::ImplBlock(_)))
    }

    // -----------------------------------------------------------------
    // Reading a header
    // -----------------------------------------------------------------

    /// Reads `block`'s header out of the places its parts live.
    pub(crate) fn impl_header(&self, block: DefId) -> ImplHeader {
        ImplHeader {
            def: block,
            self_ty: self.implemented_type(block),
            generics: self.declared_generics(block).to_vec(),
            trait_: self.results.impls.trait_of(block).cloned(),
        }
    }

    /// Returns the type `block` implements, with its arguments provided in the header.
    pub(crate) fn implemented_type(&self, block: DefId) -> Ty {
        self.results
            .types
            .ty_of_def(block)
            .expect("collect_impl_block records every impl block's self type")
    }

    /// Returns the span of `block`'s `with`-clause trait path, or the whole block when it has
    /// none.
    pub(crate) fn trait_path_span(&self, block: DefId) -> SrcSpan {
        let node = self.hir.impl_block(block);
        node.trait_path
            .as_ref()
            .map_or(node.span, |path| path.span())
    }

    /// Returns the type head `ty` is keyed on, or `None` for a type no `impl` block can name.
    pub(crate) fn type_head(&self, ty: Ty) -> Option<TypeHead> {
        match *self.tcx.kind(ty) {
            TyKind::Adt { def, .. } => Some(TypeHead::Adt(def)),
            TyKind::Primitive(prim) => Some(TypeHead::Prim(prim)),
            TyKind::Tuple(ref elems) => Some(TypeHead::Tuple(elems.len())),
            TyKind::Array { .. } => Some(TypeHead::Array),
            TyKind::Ref { mutability, .. } => Some(TypeHead::Ref(mutability)),
            TyKind::Fun { ref params, .. } => Some(TypeHead::Fun(params.len())),
            TyKind::Iso(_) => Some(TypeHead::Iso),
            _ => None,
        }
    }

    /// Returns the generic parameters `def` declares.
    pub(crate) fn declared_generics(&self, def: DefId) -> &'hir [HirId] {
        let hir: &'hir Hir = self.hir;
        match hir.def(def) {
            OwnerNode::Function(f) => &f.generics,
            OwnerNode::Struct(s) => &s.generics,
            OwnerNode::Enum(e) => &e.generics,
            OwnerNode::Trait(t) => &t.generics,
            OwnerNode::ImplBlock(e) => &e.impl_generics,
            OwnerNode::Module(_) | OwnerNode::Closure(_) => &[],
        }
    }

    // -----------------------------------------------------------------
    // Reading a trait and its members
    // -----------------------------------------------------------------

    /// Returns the declaration of `name` inside `trait_def`, if it declares one.
    pub(crate) fn trait_method(&self, trait_def: DefId, name: Symbol) -> Option<DefId> {
        self.hir
            .trait_(trait_def)
            .functions
            .iter()
            .copied()
            .find(|&function| self.hir.function(function).name.text == name)
    }

    /// Maps a trait's declared generics to the arguments it was applied to.
    pub(crate) fn trait_subst(&self, trait_def: DefId, args: &[Ty]) -> HashMap<HirId, Ty> {
        self.hir
            .trait_(trait_def)
            .generics
            .iter()
            .copied()
            .zip(args.iter().copied())
            .collect()
    }

    /// Returns the receiver mode `method` was declared with, or `None` for a free function.
    pub(crate) fn receiver_mode(&self, method: DefId) -> Option<SelfMode> {
        let function = self.hir.function(method);
        Some(self.hir.self_param(function.self_param?).mode)
    }

    /// Returns the method named `name` that `block` provides, if any.
    pub(crate) fn method_in_block(&self, block: DefId, method_name: Symbol) -> Option<DefId> {
        self.hir
            .impl_block(block)
            .methods
            .iter()
            .copied()
            .find(|&method| self.hir.function(method).name.text == method_name)
    }

    // -----------------------------------------------------------------
    // Reading a header's parts
    // -----------------------------------------------------------------

    /// Returns the index head `block`'s implemented type maps to, reporting and rejecting the forms an
    /// `impl` block is not allowed to name.
    fn impl_head(&self, block: DefId) -> Option<TypeHead> {
        let node = self.hir.impl_block(block);
        match &self.hir.ty(node.self_ty).kind {
            HirTyKind::Path { path, .. } => match path.res {
                Res::Type(Type::Def(TyDef::Struct(def) | TyDef::Enum(def))) => {
                    Some(TypeHead::Adt(def))
                }
                Res::Type(Type::Prim(prim)) => Some(TypeHead::Prim(prim)),
                Res::Type(Type::Def(TyDef::Trait(_))) => {
                    report_impl_trait(self.session, node.span);
                    None
                }
                Res::Type(Type::Generic(_)) => {
                    report_impl_generic(self.session, node.span);
                    None
                }
                Res::Err => None,
                Res::SelfTy(_) | Res::Local(_) | Res::Function(_) => unreachable!(
                    "an impl block's own path cannot resolve to Self, a local, a function, or \
                     a module"
                ),
            },
            HirTyKind::Tuple(elems) => Some(TypeHead::Tuple(elems.len())),
            HirTyKind::Array { .. } => Some(TypeHead::Array),
            HirTyKind::Ref { mutability, .. } => Some(TypeHead::Ref(*mutability)),
            HirTyKind::Function { params, .. } => Some(TypeHead::Fun(params.len())),
            HirTyKind::Iso(_) => Some(TypeHead::Iso),
            HirTyKind::Any(_) => {
                report_impl_any(self.session, node.span);
                None
            }
            HirTyKind::Dyn { .. } => {
                report_impl_dyn(self.session, node.span);
                None
            }
            HirTyKind::SelfTy(_) => {
                report_impl_bare_self(self.session, node.span);
                None
            }
            HirTyKind::Projection { .. } => None,
            HirTyKind::ImplTrait(_) => None,
            HirTyKind::Error => None,
        }
    }

    /// Returns the trait `block` implements through its `with` clause, reporting a `with` that
    /// does not name a trait.
    fn implemented_trait(&mut self, block: DefId) -> Option<TraitRef> {
        let node = self.hir.impl_block(block);

        let Some(Res::Type(Type::Def(tydef))) = node.trait_path.as_ref().map(|path| path.res)
        else {
            return None;
        };

        let def = tydef.def_id();
        if !matches!(tydef, TyDef::Trait(_)) {
            report_attempt_to_implement_with_non_trait(self.session, node.span);
            return None;
        }

        let mut args: Vec<Ty> =
            node.trait_generics
                .iter()
                .map(|&id| {
                    self.results.types.ty(id.into()).expect(
                        "collect_impl_block lowers every trait argument an impl block writes",
                    )
                })
                .collect();

        let associated_types = self
            .hir
            .trait_(def)
            .associated_types
            .iter()
            .map(|associated| {
                (
                    associated.name.text,
                    associated.default,
                    associated.name.span,
                )
            })
            .collect::<Vec<_>>();
        let definitions = node
            .associated_types
            .iter()
            .map(|definition| (definition.name.text, definition.ty))
            .collect::<Vec<_>>();
        let self_ty = self.implemented_type(block);

        for (name, default, name_span) in associated_types {
            if let Some((_, ty)) = definitions.iter().find(|(defined, _)| *defined == name) {
                let ty =
                    self.results.types.ty((*ty).into()).unwrap_or_else(|| {
                        panic!("collect_impl_block lowers every associated type")
                    });
                args.push(ty);
                continue;
            }

            if let Some(default) = default {
                let default = self.lower_ty(default);
                args.push(self.subst_sig_ty(default, &HashMap::new(), self_ty));
                continue;
            }

            report_missing_associated_type(
                self.session,
                self.hir,
                def,
                self.session.resolve(name).as_ref(),
                name_span,
            );
            args.push(self.tcx.error());
        }

        Some(TraitRef { def, args })
    }
}

#[cfg(test)]
mod tests {
    use super::TypeHead;
    use crate::hir::Hir;
    use crate::testing::{TypeckStage, checker_through, lower_to_hir};
    use crate::typeck::Typeck;

    fn indexed<'hir>(hir: &'hir Hir) -> Typeck<'hir> {
        let mut checker = checker_through(hir, TypeckStage::Collect);
        crate::testing::clear_diagnostics();
        checker.collect_traits();
        checker
    }

    #[test]
    fn an_inherent_impl_is_indexed_against_the_type_it_implements() {
        let hir = lower_to_hir(
            "struct Foo {}
             impl Foo { fun get(&self) {} }",
        );
        let checker = indexed(&hir);

        assert_eq!(checker.results.impls.len(), 1);
        let block = checker.results.impls.for_type(foo(&checker))[0];
        assert!(
            checker.results.impls.trait_of(block).is_none(),
            "an inherent impl has no trait"
        );
        assert_eq!(hir.impl_block(block).methods.len(), 1);
        assert!(
            crate::testing::messages().is_empty(),
            "{:?}",
            crate::testing::messages()
        );
    }

    #[test]
    fn a_primitive_impl_is_indexed_against_the_primitive() {
        let hir = lower_to_hir("impl i32 { fun get(&self) -> i32 { return *self; } }");
        let checker = indexed(&hir);

        assert_eq!(checker.results.impls.len(), 1);
        let head = TypeHead::Prim(crate::nameres::PrimTy::I32);
        let block = checker.results.impls.for_type(head)[0];
        assert!(checker.results.impls.trait_of(block).is_none());
        assert!(
            crate::testing::messages().is_empty(),
            "{:?}",
            crate::testing::messages()
        );
    }

    #[test]
    fn a_trait_impl_records_the_trait_it_implements() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             struct Foo {}
             impl Foo with Show { fun show(&self) {} }",
        );
        let checker = indexed(&hir);

        let block = checker.results.impls.for_type(foo(&checker))[0];
        let trait_ref = checker
            .results
            .impls
            .trait_of(block)
            .expect("`impl Foo with Show` implements a trait");
        assert!(trait_ref.args.is_empty());
        assert!(
            crate::testing::messages().is_empty(),
            "{:?}",
            crate::testing::messages()
        );
    }

    #[test]
    fn an_impls_generics_are_the_blocks_own_parameters() {
        let hir = lower_to_hir(
            "struct Wrap<T> { inner: T }
             impl<T> Wrap<T> { fun get(&self) {} }",
        );
        let checker = indexed(&hir);
        let block = checker.results.impls.for_type(wrap(&checker))[0];

        let generics = checker.declared_generics(block);
        assert_eq!(generics.len(), 1);
        assert_eq!(generics[0].owner, block);
    }

    #[test]
    fn a_tuple_impl_is_indexed_against_its_arity() {
        let hir = lower_to_hir("impl (i32, i32) { fun get(&self) {} }");
        let checker = indexed(&hir);

        assert_eq!(checker.results.impls.len(), 1);
        let head = TypeHead::Tuple(2);
        let block = checker.results.impls.for_type(head)[0];
        assert!(checker.results.impls.trait_of(block).is_none());
        assert!(
            crate::testing::messages().is_empty(),
            "{:?}",
            crate::testing::messages()
        );
    }

    #[test]
    fn implementing_an_unsized_array_is_accepted() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             impl [i32] with Show { fun show(&self) {} }",
        );
        let checker = indexed(&hir);

        assert!(!checker.results.impls.is_empty());
        assert!(
            crate::testing::messages().is_empty(),
            "{:?}",
            crate::testing::messages()
        );
    }

    #[test]
    fn implementing_a_type_parameter_is_reported_and_dropped() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             impl<T> T with Show { fun show(&self) {} }",
        );
        let checker = indexed(&hir);

        assert_eq!(
            crate::testing::messages(),
            ["an impl block cannot target a generic type parameter"]
        );
        assert!(
            checker.results.impls.is_empty(),
            "a rejected impl must not reach the index"
        );
    }

    #[test]
    fn implementing_any_is_reported_and_dropped() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             impl any i32 with Show { fun show(&self) {} }",
        );
        let checker = indexed(&hir);

        assert_eq!(
            crate::testing::messages(),
            ["an impl block cannot target `any`"]
        );
        assert!(
            checker.results.impls.is_empty(),
            "a rejected impl must not reach the index"
        );
    }

    #[test]
    fn implementing_a_dyn_trait_is_reported_and_dropped() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             impl dyn Show with Show { fun show(&self) {} }",
        );
        let checker = indexed(&hir);

        assert_eq!(
            crate::testing::messages(),
            ["an impl block cannot target `dyn Trait`"]
        );
        assert!(
            checker.results.impls.is_empty(),
            "a rejected impl must not reach the index"
        );
    }

    #[test]
    fn implementing_a_trait_is_reported_and_dropped() {
        let hir = lower_to_hir(
            "trait Show { fun show(&self); }
             impl Show { fun show(&self) {} }",
        );
        let checker = indexed(&hir);

        assert_eq!(
            crate::testing::messages(),
            ["an impl block cannot target a trait"]
        );
        assert!(checker.results.impls.is_empty());
    }

    #[test]
    fn implementing_an_unresolved_path_reports_nothing_further() {
        let hir = lower_to_hir("impl Nope { fun get(&self) {} }");
        let checker = indexed(&hir);

        assert!(
            crate::testing::messages().is_empty(),
            "name resolution already reported the missing name: {:?}",
            crate::testing::messages()
        );
        assert!(checker.results.impls.is_empty());
    }

    #[test]
    fn implementing_something_that_is_not_a_trait_is_reported() {
        let hir = lower_to_hir(
            "struct Foo {}
             struct Bar {}
             impl Foo with Bar {}",
        );
        let checker = indexed(&hir);

        assert_eq!(crate::testing::messages(), ["`with` must name a trait"]);
        assert_eq!(checker.results.impls.len(), 1);
    }

    #[test]
    fn a_type_with_no_impls_has_an_empty_bucket() {
        let hir = lower_to_hir("struct Foo {}");
        let checker = indexed(&hir);

        assert!(checker.results.impls.for_type(foo(&checker)).is_empty());
        assert!(checker.results.impls.implemented_types().is_empty());
    }

    fn foo(checker: &Typeck<'_>) -> TypeHead {
        TypeHead::Adt(crate::testing::named_def(checker.hir, "Foo"))
    }

    fn wrap(checker: &Typeck<'_>) -> TypeHead {
        TypeHead::Adt(crate::testing::named_def(checker.hir, "Wrap"))
    }
}
