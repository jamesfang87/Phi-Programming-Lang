//! Lowers AST types.

use crate::ast;
use crate::driver::source::SrcSpan;
use crate::hir::lower::owner::OwnerLowerer;
use crate::hir::{TyId, TyKind};

impl OwnerLowerer<'_, '_> {
    pub(super) fn lower_ty(&mut self, ty: &ast::Ty) -> TyId {
        self.lower_ty_kind(ty.id, &ty.kind, ty.span)
    }

    pub(super) fn lower_ty_kind(
        &mut self,
        node_id: ast::NodeId,
        kind: &ast::TyKind,
        span: SrcSpan,
    ) -> TyId {
        self.synth_ty(span, |low, _id| match kind {
            ast::TyKind::SelfTy => TyKind::SelfTy(Vec::new()),
            ast::TyKind::Path { path, args } => TyKind::Path {
                path: low.cx.lower_path(node_id, path),
                args: args.iter().map(|a| low.lower_ty(a)).collect(),
            },
            ast::TyKind::Ref { base, mutability } => TyKind::Ref {
                base: low.lower_ty(base),
                mutability: *mutability,
            },
            ast::TyKind::Any(base) => TyKind::Any(low.lower_ty(base)),
            ast::TyKind::Iso(base) => TyKind::Iso(low.lower_ty(base)),
            ast::TyKind::Tuple(tys) => TyKind::Tuple(tys.iter().map(|t| low.lower_ty(t)).collect()),
            ast::TyKind::Array { elem, len } => TyKind::Array {
                elem: low.lower_ty(elem),
                len: len.as_ref().map(|e| low.lower_expr(e)),
            },
            ast::TyKind::Function { params, ret } => TyKind::Function {
                params: params.iter().map(|p| low.lower_ty(p)).collect(),
                ret: ret.as_ref().map(|r| low.lower_ty(r)),
            },
            ast::TyKind::Dyn { path, args } => TyKind::Dyn {
                path: low.cx.lower_path(node_id, path),
                args: args.iter().map(|a| low.lower_ty(a)).collect(),
            },
            ast::TyKind::ImplTrait(bounds) => TyKind::ImplTrait(
                bounds
                    .iter()
                    .map(|bound| crate::hir::Bound {
                        path: low.cx.lower_path(node_id, &bound.path),
                        args: bound.args.iter().map(|arg| low.lower_ty(arg)).collect(),
                        span: bound.span,
                    })
                    .collect(),
            ),
            ast::TyKind::Projection {
                base,
                trait_path,
                name,
            } => TyKind::Projection {
                base: low.lower_ty(base),
                trait_path: trait_path
                    .as_ref()
                    .map(|path| low.cx.lower_path(node_id, path)),
                name: *name,
            },
            ast::TyKind::Error => TyKind::Error,
        })
    }
}
