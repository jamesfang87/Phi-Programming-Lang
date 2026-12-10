use crate::hir::DefId;
use crate::typeck::ty::Ty;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum AnyMode {
    Owned,
    Ref,
    RefMut,
}

/// One monomorphized body instance for a function or closure.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Instance {
    /// The definition whose body this instance specializes.
    pub def: DefId,
    /// The `any`-mode specialization, or `None` for the ordinary body.
    pub any_mode: Option<AnyMode>,
    /// The concrete type arguments for the definition's generic parameters.
    pub args: Vec<Ty>,
    /// The concrete `Self` type for a method or trait dispatch.
    pub self_ty: Option<Ty>,
}
