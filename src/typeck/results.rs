use std::collections::{HashMap, HashSet};

use crate::hir::{BindingMode, DefId, HirId};
use crate::typeck::ty::Ty;

#[derive(Clone, Debug)]
pub struct CallArguments {
    function: Vec<Ty>,
    implementation: Vec<Ty>,
}

impl CallArguments {
    pub fn new(function: Vec<Ty>, implementation: Vec<Ty>) -> Self {
        CallArguments {
            function,
            implementation,
        }
    }

    pub fn function(&self) -> &[Ty] {
        &self.function
    }

    pub fn implementation(&self) -> &[Ty] {
        &self.implementation
    }

    pub fn all(&self) -> Vec<Ty> {
        let mut all = self.implementation.clone();
        all.extend(self.function.iter().copied());
        all
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedCall {
    pub def: DefId,
    pub arguments: CallArguments,
    pub trait_args: Vec<Ty>,
    pub self_ty: Option<Ty>,
}

impl ResolvedCall {
    pub fn all_args(&self) -> Vec<Ty> {
        self.arguments.all()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DerefMode {
    Copy,
    Move,
}

#[derive(Clone, Copy, Debug)]
pub struct PatAdjust {
    pub derefs: u32,
    pub mode: BindingMode,
}

#[derive(Default)]
pub struct CopyFacts {
    types: HashSet<Ty>,
}

impl CopyFacts {
    pub fn new() -> Self {
        CopyFacts::default()
    }

    pub fn mark(&mut self, ty: Ty) {
        self.types.insert(ty);
    }

    pub fn is_copy(&self, ty: Ty) -> bool {
        self.types.contains(&ty)
    }
}

#[derive(Default)]
pub struct TypeResolutions {
    node_types: HashMap<HirId, Ty>,
    resolved_calls: HashMap<HirId, ResolvedCall>,
    deref_modes: HashMap<HirId, DerefMode>,
    pattern_adjustments: HashMap<HirId, PatAdjust>,
    unsizing_coercions: HashMap<HirId, Ty>,
}

impl TypeResolutions {
    pub fn new() -> TypeResolutions {
        TypeResolutions::default()
    }

    pub fn record(&mut self, id: HirId, ty: Ty) {
        self.node_types.insert(id, ty);
    }

    pub fn record_def(&mut self, def: DefId, ty: Ty) {
        self.record(def.owner_id(), ty);
    }

    pub fn ty(&self, id: HirId) -> Option<Ty> {
        self.node_types.get(&id).copied()
    }

    pub fn ty_of_def(&self, def: DefId) -> Option<Ty> {
        self.ty(def.owner_id())
    }

    pub fn tys_iter(&self) -> impl Iterator<Item = (HirId, Ty)> + '_ {
        self.node_types.iter().map(|(&id, &ty)| (id, ty))
    }

    pub fn record_call(&mut self, id: HirId, def: DefId, args: Vec<Ty>) {
        self.record_method_call(id, def, args, Vec::new(), Vec::new(), None);
    }

    pub fn record_method_call(
        &mut self,
        id: HirId,
        def: DefId,
        args: Vec<Ty>,
        impl_args: Vec<Ty>,
        trait_args: Vec<Ty>,
        self_ty: Option<Ty>,
    ) {
        self.resolved_calls.insert(
            id,
            ResolvedCall {
                def,
                arguments: CallArguments::new(args, impl_args),
                trait_args,
                self_ty,
            },
        );
    }

    pub fn call(&self, id: HirId) -> Option<&ResolvedCall> {
        self.resolved_calls.get(&id)
    }

    pub fn calls_iter(&self) -> impl Iterator<Item = (HirId, &ResolvedCall)> + '_ {
        self.resolved_calls.iter().map(|(&id, call)| (id, call))
    }

    pub fn record_pat_adjust(&mut self, id: HirId, adjust: PatAdjust) {
        self.pattern_adjustments.insert(id, adjust);
    }

    pub fn pat_adjust(&self, id: HirId) -> PatAdjust {
        self.pattern_adjustments
            .get(&id)
            .copied()
            .unwrap_or(PatAdjust {
                derefs: 0,
                mode: BindingMode::Value,
            })
    }

    pub fn record_deref(&mut self, id: HirId, mode: DerefMode) {
        self.deref_modes.insert(id, mode);
    }

    pub fn deref_mode(&self, id: HirId) -> DerefMode {
        self.deref_modes[&id]
    }

    pub fn record_unsize(&mut self, id: HirId, target: Ty) {
        self.unsizing_coercions.insert(id, target);
    }

    pub fn unsize(&self, id: HirId) -> Option<Ty> {
        self.unsizing_coercions.get(&id).copied()
    }
}
