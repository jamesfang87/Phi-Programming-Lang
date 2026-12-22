use crate::ast;
use crate::ast::NodeId;
use crate::hir::lower::owner::OwnerLowerer;
use crate::hir::{
    ClosureParam, Field, Generic, HirId, Import, Node, Param, SelfParam, Variant as HirVariant,
    VariantPayload,
};

impl OwnerLowerer<'_, '_> {
    pub(super) fn lower_generics(&mut self, generics: &[ast::Generic]) -> Vec<HirId> {
        let ids: Vec<HirId> = generics
            .iter()
            .map(|g| {
                let hir_id = self.reserve();
                self.cx.record_hir_id(g.id, hir_id);
                hir_id
            })
            .collect();

        for (g, &hir_id) in generics.iter().zip(&ids) {
            let bounds = g
                .bounds
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|bound| self.lower_bound(g.id, bound))
                .collect();
            self.fill(
                hir_id,
                Node::Generic(Generic {
                    hir_id,
                    name: g.name,
                    bounds,
                    span: g.span,
                }),
            );
        }
        ids
    }

    fn lower_bound(&mut self, owner: NodeId, bound: &ast::Bound) -> crate::hir::Bound {
        let path = self.cx.lower_path(owner, &bound.path);
        let args = bound.args.iter().map(|ty| self.lower_ty(ty)).collect();
        crate::hir::Bound {
            path,
            args,
            span: bound.span,
        }
    }

    pub(super) fn lower_self_param(&mut self, sp: &ast::SelfParam) -> HirId {
        let hir_id = self.reserve();
        self.cx.record_hir_id(sp.id, hir_id);
        self.fill(
            hir_id,
            Node::SelfParam(SelfParam {
                hir_id,
                mode: sp.mode,
                span: sp.span,
            }),
        );
        hir_id
    }

    pub(super) fn lower_param(&mut self, p: &ast::Param) -> HirId {
        let hir_id = self.reserve();
        self.cx.record_hir_id(p.id, hir_id);
        let ty = self.lower_ty(&p.ty);
        self.fill(
            hir_id,
            Node::Param(Param {
                hir_id,
                name: p.name,
                ty,
                span: p.span,
            }),
        );
        hir_id
    }

    pub(super) fn lower_closure_param(&mut self, p: &ast::ClosureParam) -> HirId {
        let hir_id = self.reserve();
        self.cx.record_hir_id(p.id, hir_id);
        let ty = p.ty.as_ref().map(|t| self.lower_ty(t));
        self.fill(
            hir_id,
            Node::ClosureParam(ClosureParam {
                hir_id,
                name: p.name,
                ty,
                span: p.span,
            }),
        );
        hir_id
    }

    pub(super) fn lower_field(&mut self, f: &ast::Field) -> HirId {
        let hir_id = self.reserve();
        let ty = self.lower_ty(&f.ty);
        self.fill(
            hir_id,
            Node::Field(Field {
                hir_id,
                name: f.name,
                ty,
                visibility: f.visibility,
                span: f.span,
            }),
        );
        hir_id
    }

    pub(super) fn lower_variant(&mut self, v: &ast::Variant) -> HirId {
        let hir_id = self.reserve();
        let payload = match &v.payload {
            ast::VariantPayload::Unit => VariantPayload::Unit,
            ast::VariantPayload::Type(ty) => VariantPayload::Type(self.lower_ty(ty)),
            ast::VariantPayload::Record(fields) => {
                VariantPayload::Record(fields.iter().map(|f| self.lower_field(f)).collect())
            }
        };
        self.fill(
            hir_id,
            Node::Variant(HirVariant {
                hir_id,
                name: v.name,
                payload,
                span: v.span,
            }),
        );
        hir_id
    }

    pub(super) fn lower_import(&mut self, imp: &ast::Import) -> HirId {
        let hir_id = self.reserve();
        self.fill(
            hir_id,
            Node::Import(Import {
                hir_id,
                visibility: imp.visibility,
                path: imp.path.clone(),
                glob: imp.glob,
                alias: imp.alias,
                span: imp.span,
            }),
        );
        hir_id
    }
}
