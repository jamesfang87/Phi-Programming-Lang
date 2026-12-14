use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use crate::ast::Mutability;
use crate::hir::{DefId, HirId};
use crate::nameres::PrimTy;
use crate::session::PointerWidth;
use crate::typeck::ty::adt::AdtDef;
use crate::typeck::ty::visitor::{self, TypeVisitor};
use crate::typeck::ty::{InferVar, Ty, TyKind};

#[derive(Default)]
struct TyInterner {
    tykinds: Vec<TyKind>,
    handles: HashMap<TyKind, Ty>,
    vars: InferVarSupply,
}

impl TyInterner {
    fn intern(&mut self, kind: TyKind) -> Ty {
        if let Some(&ty) = self.handles.get(&kind) {
            return ty;
        }

        let ty = Ty::from_usize(self.tykinds.len());
        self.tykinds.push(kind.clone());
        self.handles.insert(kind, ty);
        ty
    }

    fn kind(&self, ty: Ty) -> &TyKind {
        self.tykinds
            .get(ty.index())
            .expect("a Ty handle from another TyCtx (or one built by hand)")
    }
}

#[derive(Default)]
struct DeclFacts {
    adts: HashMap<DefId, AdtDef>,
    maybe_uninit: Option<DefId>,
    maybe_uninit_set: bool,
    drop_methods: HashMap<DefId, DefId>,
    drop_methods_set: bool,
}

pub struct TyCtx {
    interner: TyInterner,
    pointer_width: PointerWidth,
    decl_facts: DeclFacts,
}

impl Default for TyCtx {
    fn default() -> Self {
        TyCtx::new()
    }
}

#[derive(Default)]
struct InferVarSupply {
    next_id: u32,
}

impl InferVarSupply {
    fn fresh_var(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}

impl TyCtx {
    pub fn new() -> Self {
        TyCtx::with_pointer_width(PointerWidth::host())
    }

    pub fn with_pointer_width(pointer_width: PointerWidth) -> Self {
        TyCtx {
            interner: TyInterner::default(),
            pointer_width,
            decl_facts: DeclFacts::default(),
        }
    }

    pub fn pointer_width(&self) -> PointerWidth {
        self.pointer_width
    }

    pub fn intern(&mut self, kind: TyKind) -> Ty {
        self.interner.intern(kind)
    }

    pub fn kind(&self, ty: Ty) -> &TyKind {
        self.interner.kind(ty)
    }

    pub fn error(&mut self) -> Ty {
        self.intern(TyKind::Error)
    }

    pub fn never(&mut self) -> Ty {
        self.intern(TyKind::Never)
    }

    pub fn unit(&mut self) -> Ty {
        self.intern(TyKind::Unit)
    }

    pub fn mk_prim(&mut self, prim: PrimTy) -> Ty {
        self.intern(TyKind::Primitive(prim))
    }

    pub fn mk_adt(&mut self, def: DefId, args: Vec<Ty>) -> Ty {
        self.intern(TyKind::Adt { def, args })
    }

    pub fn mk_generic(&mut self, param: HirId) -> Ty {
        self.intern(TyKind::Generic(param))
    }

    pub fn mk_self_param(&mut self, trait_: DefId) -> Ty {
        self.intern(TyKind::SelfTy(trait_))
    }

    pub fn mk_ref(&mut self, base: Ty, mutability: Mutability) -> Ty {
        self.intern(TyKind::Ref { base, mutability })
    }

    pub fn mk_any(&mut self, base: Ty) -> Ty {
        self.intern(TyKind::Any(base))
    }

    pub fn mk_iso(&mut self, base: Ty) -> Ty {
        self.intern(TyKind::Iso(base))
    }

    pub fn mk_tuple(&mut self, elems: Vec<Ty>) -> Ty {
        self.intern(TyKind::Tuple(elems))
    }

    pub fn mk_array(&mut self, elem: Ty, len: Option<u64>) -> Ty {
        self.intern(TyKind::Array { elem, len })
    }

    pub fn mk_fun(&mut self, params: Vec<Ty>, ret: Option<Ty>) -> Ty {
        self.intern(TyKind::Fun { params, ret })
    }

    pub fn mk_dyn(&mut self, trait_: DefId, args: Vec<Ty>) -> Ty {
        self.intern(TyKind::Dyn { trait_, args })
    }

    pub fn enum_variant_count(&self, def: DefId) -> Option<usize> {
        match self.adt(def) {
            AdtDef::Struct { .. } => None,
            AdtDef::Enum { variants, .. } => Some(variants.len()),
        }
    }

    pub fn struct_field_tys(&mut self, def: DefId, args: &[Ty]) -> Vec<Ty> {
        let AdtDef::Struct { generics, fields } = self.adt(def) else {
            panic!("struct_field_tys: {def:?} is an enum, not a struct");
        };
        let (generics, fields) = (generics.clone(), fields.clone());
        self.subst_declared_tys(&generics, &fields, args)
    }

    pub fn variant_field_tys(&mut self, def: DefId, args: &[Ty], variant: usize) -> Vec<Ty> {
        let AdtDef::Enum { generics, variants } = self.adt(def) else {
            panic!("variant_field_tys: {def:?} is a struct, not an enum");
        };
        let (generics, fields) = (generics.clone(), variants[variant].clone());
        self.subst_declared_tys(&generics, &fields, args)
    }

    pub fn needs_drop(&mut self, ty: Ty) -> bool {
        self.needs_drop_with(&mut HashSet::new(), ty)
    }

    fn needs_drop_with(&mut self, visiting: &mut HashSet<Ty>, ty: Ty) -> bool {
        match self.kind(ty).clone() {
            TyKind::Iso(_) | TyKind::Fun { .. } => true,
            TyKind::Array { elem, .. } => self.needs_drop_with(visiting, elem),
            TyKind::Tuple(elems) => elems
                .into_iter()
                .any(|elem| self.needs_drop_with(visiting, elem)),
            TyKind::Adt { def, args } => {
                if self.is_maybe_uninit(def) {
                    return false;
                }
                if self.drop_method_for(def).is_some() {
                    return true;
                }
                if !visiting.insert(ty) {
                    return false;
                }
                let needs_drop = self.adt_needs_drop_with(visiting, def, &args);
                visiting.remove(&ty);
                needs_drop
            }
            _ => false,
        }
    }

    /// Returns whether any field an ADT holds by value needs dropping.
    fn adt_needs_drop_with(&mut self, visiting: &mut HashSet<Ty>, def: DefId, args: &[Ty]) -> bool {
        match self.enum_variant_count(def) {
            None => {
                let fields = self.struct_field_tys(def, args);
                self.fields_need_drop_with(visiting, fields)
            }
            Some(variant_count) => (0..variant_count).any(|variant| {
                let fields = self.variant_field_tys(def, args, variant);
                self.fields_need_drop_with(visiting, fields)
            }),
        }
    }

    fn fields_need_drop_with(&mut self, visiting: &mut HashSet<Ty>, fields: Vec<Ty>) -> bool {
        fields
            .into_iter()
            .any(|field| self.needs_drop_with(visiting, field))
    }

    fn adt(&self, def: DefId) -> &AdtDef {
        self.decl_facts
            .adts
            .get(&def)
            .unwrap_or_else(|| panic!("{def:?} does not name an ADT"))
    }

    fn subst_declared_tys(&mut self, generics: &[HirId], declared: &[Ty], args: &[Ty]) -> Vec<Ty> {
        let subst = crate::typeck::ty::visitor::Subst {
            generics: generics.iter().copied().zip(args.iter().copied()).collect(),
            self_ty: None,
        };
        declared
            .iter()
            .map(|&ty| crate::typeck::ty::visitor::subst_ty(self, ty, &subst))
            .collect()
    }

    pub(crate) fn set_adts(&mut self, adts: HashMap<DefId, AdtDef>) {
        assert!(
            self.decl_facts.adts.is_empty(),
            "Attempt to recollect ADT definitions (which are only to be collected once)"
        );
        self.decl_facts.adts = adts;
    }

    pub(crate) fn set_maybe_uninit(&mut self, def: Option<DefId>) {
        assert!(
            !self.decl_facts.maybe_uninit_set,
            "attempt to set MaybeUninit twice"
        );
        self.decl_facts.maybe_uninit = def;
        self.decl_facts.maybe_uninit_set = true;
    }

    /// Returns whether `def` is `core::mem::MaybeUninit`, whose layout is its argument's and
    /// which is never dropped.
    pub fn is_maybe_uninit(&self, def: DefId) -> bool {
        self.decl_facts.maybe_uninit == Some(def)
    }

    pub(crate) fn set_drop_methods(&mut self, methods: HashMap<DefId, DefId>) {
        assert!(
            !self.decl_facts.drop_methods_set,
            "attempt to set drop methods twice"
        );
        self.decl_facts.drop_methods = methods;
        self.decl_facts.drop_methods_set = true;
    }

    /// Returns the `Drop::drop` method `def`'s type implements, if it has one.
    pub fn drop_method_for(&self, def: DefId) -> Option<DefId> {
        self.decl_facts.drop_methods.get(&def).copied()
    }

    /// Returns whether `method` is some type's `Drop::drop`.
    pub fn is_drop_method(&self, method: DefId) -> bool {
        self.decl_facts
            .drop_methods
            .values()
            .any(|&drop| drop == method)
    }

    pub fn contains_ref(&self, ty: Ty) -> bool {
        visitor::any_ty_outside_funs(self, ty, |tcx, ty| {
            matches!(
                tcx.kind(ty),
                TyKind::Ref { .. } | TyKind::Primitive(PrimTy::Str)
            )
        })
    }

    pub fn contains_bare_dyn(&self, ty: Ty) -> bool {
        visitor::walk(&mut BareDynVisitor, self, ty).is_break()
    }

    pub fn contains_any(&self, ty: Ty) -> bool {
        visitor::any_ty_outside_funs(self, ty, |tcx, ty| matches!(tcx.kind(ty), TyKind::Any(_)))
    }

    pub fn next_infer_var(&mut self) -> Ty {
        let var = InferVar::Any(self.interner.vars.fresh_var());
        self.intern(TyKind::Var(var))
    }

    pub fn next_int_var(&mut self) -> Ty {
        let var = InferVar::Int(self.interner.vars.fresh_var());
        self.intern(TyKind::Var(var))
    }

    pub fn next_float_var(&mut self) -> Ty {
        let var = InferVar::Float(self.interner.vars.fresh_var());
        self.intern(TyKind::Var(var))
    }
}

struct BareDynVisitor;

impl TypeVisitor for BareDynVisitor {
    type Output = ();

    fn visit(&mut self, tcx: &TyCtx, ty: Ty) -> ControlFlow<()> {
        if matches!(tcx.kind(ty), TyKind::Dyn { .. }) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    fn children(&mut self, tcx: &TyCtx, ty: Ty) -> Vec<Ty> {
        match tcx.kind(ty) {
            TyKind::Fun { .. } => Vec::new(),
            TyKind::Ref { base, .. } | TyKind::Iso(base)
                if matches!(tcx.kind(*base), TyKind::Dyn { .. }) =>
            {
                Vec::new()
            }
            _ => visitor::children(tcx, ty),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structurally_equal_types_intern_to_the_same_handle() {
        let mut tcx = TyCtx::new();
        let a = tcx.mk_prim(PrimTy::I32);
        let b = tcx.mk_prim(PrimTy::I32);
        assert_eq!(a, b);

        let ref_a = tcx.mk_ref(a, Mutability::Immutable);
        let ref_b = tcx.mk_ref(b, Mutability::Immutable);
        assert_eq!(ref_a, ref_b);
    }

    #[test]
    fn types_that_differ_intern_to_different_handles() {
        let mut tcx = TyCtx::new();
        let i32_ty = tcx.mk_prim(PrimTy::I32);
        let i64_ty = tcx.mk_prim(PrimTy::I64);
        assert_ne!(i32_ty, i64_ty);

        let shared = tcx.mk_ref(i32_ty, Mutability::Immutable);
        let unique = tcx.mk_ref(i32_ty, Mutability::Mutable);
        assert_ne!(shared, unique);
    }

    #[test]
    fn a_handle_looks_its_own_kind_back_up() {
        let mut tcx = TyCtx::new();
        let elem = tcx.mk_prim(PrimTy::Bool);
        let tuple = tcx.mk_tuple(vec![elem, elem]);

        let TyKind::Tuple(elems) = tcx.kind(tuple) else {
            panic!("a tuple type interns as TyKind::Tuple");
        };
        assert_eq!(elems, &[elem, elem]);
    }

    #[test]
    fn every_inference_variable_is_distinct() {
        let mut tcx = TyCtx::new();
        let vars = [
            tcx.next_infer_var(),
            tcx.next_infer_var(),
            tcx.next_int_var(),
            tcx.next_float_var(),
        ];

        for (i, &a) in vars.iter().enumerate() {
            for &b in &vars[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn two_contexts_number_their_variables_independently() {
        let mut first = TyCtx::new();
        let mut second = TyCtx::new();
        assert_eq!(first.next_infer_var(), second.next_infer_var());
    }

    #[test]
    fn needs_drop_terminates_on_a_recursive_struct() {
        let mut tcx = TyCtx::new();
        let def = DefId::from_usize(1);
        let adt = tcx.mk_adt(def, vec![]);
        tcx.set_adts(HashMap::from([(
            def,
            AdtDef::Struct {
                generics: vec![],
                fields: vec![adt],
            },
        )]));

        assert!(!tcx.needs_drop(adt));
    }
}
