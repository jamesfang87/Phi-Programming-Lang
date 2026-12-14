use std::collections::HashMap;

use crate::ast::{self, NodeId};
use crate::hir::builder::DefIdAllocator;
use crate::hir::ids::{DefId, HirId};
use crate::hir::lower::owner::OwnerLowerer;
use crate::hir::{
    Arena, AssociatedType, AssociatedTypeDef, Enum, Function, Generic, Hir, ImplBlock, Local,
    Module, Node, OwnerNode, Res, Struct, Trait, TyDef, Type,
};
use crate::nameres::NameResolutions;
use crate::nameres::{LocalRes as SLocal, Res as SRes, TyDefRes as STyDef, TypeRes as SType};
use crate::session::Session;

pub(super) struct LoweringCtx<'res> {
    pub(super) session: &'res Session,
    pub(super) def_id_allocator: DefIdAllocator,
    pub(super) def_ids: HashMap<NodeId, DefId>,
    pub(super) hir_ids: HashMap<NodeId, HirId>,
    arenas: Vec<Option<Arena>>,
    nameres: &'res NameResolutions,
}

impl<'res> LoweringCtx<'res> {
    pub(super) fn new(session: &'res Session, nameres: &'res NameResolutions) -> Self {
        LoweringCtx {
            session,
            def_id_allocator: DefIdAllocator::new(),
            def_ids: HashMap::new(),
            arenas: Vec::new(),
            nameres,
            hir_ids: HashMap::new(),
        }
    }

    pub(super) fn record_hir_id(&mut self, node: NodeId, hir_id: HirId) {
        self.hir_ids.insert(node, hir_id);
    }

    pub(super) fn insert_arena(&mut self, def_id: DefId, arena: Arena) {
        let index = def_id.index();
        if self.arenas.len() <= index {
            self.arenas.resize_with(index + 1, || None);
        }
        self.arenas[index] = Some(arena);
    }

    #[cfg(test)]
    pub(super) fn has_arenas(&self) -> bool {
        !self.arenas.is_empty()
    }

    fn def_id_of(&self, node: NodeId, what: &str) -> DefId {
        match self.def_ids.get(&node) {
            Some(&def_id) => def_id,
            None => panic!("{}", missing_def_id_message(node, what)),
        }
    }

    fn hir_id_of(&self, node: NodeId, what: &str) -> HirId {
        match self.hir_ids.get(&node) {
            Some(&hir_id) => hir_id,
            None => panic!("{}", missing_hir_id_message(node, what)),
        }
    }

    fn translate_res(&self, res: SRes) -> Res {
        match res {
            SRes::Err => Res::Err,
            SRes::Function(node) => Res::Function(self.def_id_of(node, "a function item")),
            SRes::Type(ty) => Res::Type(self.translate_type(ty)),
            SRes::SelfTy(ty) => Res::SelfTy(self.translate_type(ty)),
            SRes::Local(SLocal::Param(node)) => {
                Res::Local(Local::Param(self.hir_id_of(node, "a parameter")))
            }
            SRes::Local(SLocal::SelfParam(node)) => {
                Res::Local(Local::SelfParam(self.hir_id_of(node, "a self parameter")))
            }
            SRes::Local(SLocal::Variable(node)) => {
                Res::Local(Local::Variable(self.hir_id_of(node, "a binding pattern")))
            }
        }
    }

    fn translate_type(&self, ty: SType) -> Type {
        match ty {
            SType::Prim(prim) => Type::Prim(prim),
            SType::Generic(node) => Type::Generic(self.hir_id_of(node, "a generic parameter")),
            SType::Def(STyDef::Struct(node)) => {
                Type::Def(TyDef::Struct(self.def_id_of(node, "a struct item")))
            }
            SType::Def(STyDef::Enum(node)) => {
                Type::Def(TyDef::Enum(self.def_id_of(node, "an enum item")))
            }
            SType::Def(STyDef::Trait(node)) => {
                Type::Def(TyDef::Trait(self.def_id_of(node, "a trait item")))
            }
        }
    }

    pub(super) fn try_lower_path(
        &self,
        owner: NodeId,
        path: &ast::Path,
    ) -> Option<crate::hir::Path> {
        let res = self.nameres.get(owner, path)?;
        Some(crate::hir::Path {
            segments: path.segments.clone(),
            res: self.translate_res(res),
        })
    }

    pub(super) fn lower_path(&self, owner: NodeId, path: &ast::Path) -> crate::hir::Path {
        match self.try_lower_path(owner, path) {
            Some(lowered) => lowered,
            None => panic!("{}", unresolved_path_message(self.session, owner, path)),
        }
    }

    /// Allocates a method's `DefId` and records it under the method node, so a path such as
    /// `String::empty` can resolve straight to it.
    fn prealloc_method(&mut self, method: &ast::Function, parent: DefId) {
        let def_id = self.def_id_allocator.alloc(Some(parent));
        self.def_ids.insert(method.id, def_id);
    }

    /// Returns the `DefId`s of `methods` in declaration order.
    fn method_def_ids(&self, methods: &[ast::Function]) -> Vec<DefId> {
        methods
            .iter()
            .map(|method| self.def_id_of(method.id, "a method"))
            .collect()
    }

    pub(super) fn prealloc_item(&mut self, module: DefId, item: &ast::Item) {
        let def_id = match &item.kind {
            ast::ItemKind::Function(_)
            | ast::ItemKind::Struct(_)
            | ast::ItemKind::Enum(_)
            | ast::ItemKind::Trait(_)
            | ast::ItemKind::ImplBlock(_) => self.def_id_allocator.alloc(Some(module)),
            ast::ItemKind::Error => {
                return;
            }
        };
        self.def_ids.insert(item.id, def_id);

        match &item.kind {
            ast::ItemKind::Trait(t) => {
                for method in &t.functions {
                    self.prealloc_method(method, def_id);
                }
            }
            ast::ItemKind::ImplBlock(e) => {
                for method in &e.methods {
                    self.prealloc_method(method, def_id);
                }
            }
            _ => {}
        }
    }

    pub(super) fn lower_module(
        &mut self,
        def_id: DefId,
        module: &ast::Module,
        child_modules: Vec<DefId>,
    ) {
        let mut items = child_modules;
        for item in &module.items {
            if let Some(item_id) = self.lower_item(item) {
                items.push(item_id);
            }
        }

        let mut ow = OwnerLowerer::new(self, def_id);
        let root = ow.root();
        let imports = module
            .imports
            .iter()
            .map(|imp| ow.lower_import(imp))
            .collect();
        ow.fill(
            root,
            OwnerNode::Module(Module {
                hir_id: root,
                items,
                imports,
                span: module.path.span(),
                path: module.path.clone(),
            }),
        );
        ow.finish();
    }

    fn lower_item(&mut self, item: &ast::Item) -> Option<DefId> {
        match &item.kind {
            ast::ItemKind::Function(f) => {
                let item_id = self.def_ids[&item.id];
                Some(self.lower_function(item_id, f))
            }
            ast::ItemKind::Struct(s) => {
                let item_id = self.def_ids[&item.id];
                Some(self.lower_struct(item_id, s))
            }
            ast::ItemKind::Enum(e) => {
                let item_id = self.def_ids[&item.id];
                Some(self.lower_enum(item_id, e))
            }
            ast::ItemKind::Trait(t) => {
                let item_id = self.def_ids[&item.id];
                let method_ids = self.method_def_ids(&t.functions);
                Some(self.lower_trait(item_id, method_ids, t))
            }
            ast::ItemKind::ImplBlock(e) => {
                let item_id = self.def_ids[&item.id];
                let method_ids = self.method_def_ids(&e.methods);
                Some(self.lower_impl_block(item.id, item_id, method_ids, e))
            }
            ast::ItemKind::Error => None,
        }
    }

    pub(super) fn lower_function(&mut self, item_id: DefId, f: &ast::Function) -> DefId {
        let mut ow = OwnerLowerer::new(self, item_id);
        let root = ow.root();
        let generics = ow.lower_generics(&f.generics);
        let self_param = f.self_param.as_ref().map(|sp| ow.lower_self_param(sp));
        let params = f.params.iter().map(|p| ow.lower_param(p)).collect();
        let ret = f.ret.as_ref().map(|t| ow.lower_ty(t));
        let block = f.block.as_ref().map(|b| ow.lower_block(b));
        ow.fill(
            root,
            OwnerNode::Function(Function {
                hir_id: root,
                visibility: f.visibility,
                name: f.name,
                generics,
                self_param,
                params,
                ret,
                block,
                span: f.span,
            }),
        );
        ow.finish()
    }

    fn lower_struct(&mut self, item_id: DefId, s: &ast::Struct) -> DefId {
        let mut ow = OwnerLowerer::new(self, item_id);
        let root = ow.root();
        let generics = ow.lower_generics(&s.generics);
        let fields = s.fields.iter().map(|f| ow.lower_field(f)).collect();
        ow.fill(
            root,
            OwnerNode::Struct(Struct {
                hir_id: root,
                visibility: s.visibility,
                name: s.name,
                generics,
                fields,
                span: s.span,
            }),
        );
        ow.finish()
    }

    fn lower_enum(&mut self, item_id: DefId, e: &ast::Enum) -> DefId {
        let mut ow = OwnerLowerer::new(self, item_id);
        let root = ow.root();
        let generics = ow.lower_generics(&e.generics);
        let variants = e.variants.iter().map(|v| ow.lower_variant(v)).collect();
        ow.fill(
            root,
            OwnerNode::Enum(Enum {
                hir_id: root,
                visibility: e.visibility,
                name: e.name,
                generics,
                variants,
                span: e.span,
            }),
        );
        ow.finish()
    }

    fn lower_trait(&mut self, item_id: DefId, method_ids: Vec<DefId>, t: &ast::Trait) -> DefId {
        let mut ow = OwnerLowerer::new(self, item_id);
        let root = ow.root();
        let mut generics = ow.lower_generics(&t.generics);
        let mut associated_types = Vec::with_capacity(t.associated_types.len());
        for declaration in &t.associated_types {
            let parameter = ow.reserve();
            ow.fill(
                parameter,
                Node::Generic(Generic {
                    hir_id: parameter,
                    name: declaration.name,
                    bounds: Vec::new(),
                    span: declaration.span,
                }),
            );
            let default = declaration.default.as_ref().map(|ty| ow.lower_ty(ty));
            generics.push(parameter);
            associated_types.push(AssociatedType {
                name: declaration.name,
                parameter,
                default,
                span: declaration.span,
            });
        }
        ow.fill(
            root,
            OwnerNode::Trait(Trait {
                hir_id: root,
                visibility: t.visibility,
                name: t.name,
                generics,
                functions: method_ids.clone(),
                associated_types,
                span: t.span,
            }),
        );
        let trait_id = ow.finish();

        debug_assert_eq!(method_ids.len(), t.functions.len());
        for (f, id) in t.functions.iter().zip(method_ids) {
            self.lower_function(id, f);
        }
        trait_id
    }

    fn lower_impl_block(
        &mut self,
        node_id: NodeId,
        item_id: DefId,
        method_ids: Vec<DefId>,
        e: &ast::ImplBlock,
    ) -> DefId {
        let mut ow = OwnerLowerer::new(self, item_id);
        let root = ow.root();
        let impl_generics = ow.lower_generics(&e.impl_generics);
        let self_ty = ow.lower_ty(&e.self_ty);
        let trait_generics = e
            .trait_generics
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|t| ow.lower_ty(t))
            .collect();
        let trait_path = e
            .trait_path
            .as_ref()
            .and_then(|p| ow.cx.try_lower_path(node_id, p));
        let associated_types = e
            .associated_types
            .iter()
            .map(|definition| AssociatedTypeDef {
                name: definition.name,
                ty: ow.lower_ty(&definition.ty),
                span: definition.span,
            })
            .collect();
        ow.fill(
            root,
            OwnerNode::ImplBlock(ImplBlock {
                hir_id: root,
                impl_generics,
                self_ty,
                trait_generics,
                trait_path,
                methods: method_ids.clone(),
                associated_types,
                span: e.span,
            }),
        );
        let impl_id = ow.finish();

        debug_assert_eq!(method_ids.len(), e.methods.len());
        for (f, id) in e.methods.iter().zip(method_ids) {
            self.lower_function(id, f);
        }
        impl_id
    }

    pub(super) fn finish(self, root_module: DefId) -> Hir {
        debug_assert_eq!(
            self.arenas.len(),
            self.def_id_allocator.len(),
            "every allocated DefId owns exactly one arena"
        );
        let arenas: Vec<Arena> = self
            .arenas
            .into_iter()
            .map(|arena| arena.expect("every allocated DefId owns exactly one arena"))
            .collect();

        let lang_items =
            crate::langitems::hir::LangItems::from_ast(&self.nameres.lang_items, |node| {
                self.def_ids.get(&node).copied()
            });

        let parent_of = self.def_id_allocator.finish();

        Hir {
            arenas,
            parent_of,
            root_module,
            lang_items,
        }
    }
}

fn missing_def_id_message(node: NodeId, what: &str) -> String {
    format!("lowering bug: {node:?}, expected to already have a DefId as {what}, has none")
}

fn missing_hir_id_message(node: NodeId, what: &str) -> String {
    format!("lowering bug: {node:?}, expected to already have a HirId as {what}, has none")
}

fn unresolved_path_message(session: &Session, owner: NodeId, path: &ast::Path) -> String {
    let path_text = path
        .segments
        .iter()
        .map(|segment| session.resolve(segment.text))
        .collect::<Vec<_>>()
        .join("::");
    format!("lowering bug: {owner:?} owns no recorded resolution for the path `{path_text}`.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::source::SrcSpan;

    #[test]
    fn a_missing_definition_message_names_the_node_and_role() {
        let message =
            missing_def_id_message(crate::testing::session().next_node_id(), "a function item");

        assert!(message.contains("expected to already have a DefId as a function item"));
    }

    #[test]
    fn a_missing_hir_id_message_names_the_node_and_role() {
        let message = missing_hir_id_message(crate::testing::session().next_node_id(), "a block");

        assert!(message.contains("expected to already have a HirId as a block"));
    }

    #[test]
    fn an_unresolved_path_message_prints_the_qualified_path() {
        let session = crate::testing::session();
        let path = ast::Path {
            segments: vec![
                ast::Ident {
                    text: session.intern("core"),
                    span: SrcSpan::new(0, 4),
                },
                ast::Ident {
                    text: session.intern("mem"),
                    span: SrcSpan::new(6, 9),
                },
            ],
        };

        let message =
            unresolved_path_message(session, crate::testing::session().next_node_id(), &path);

        assert!(message.contains("`core::mem`"), "{message}");
    }
}
