use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use crate::ast::{Ast, Ident, Import, ItemKind, NodeId, Path, Symbol, TyKind, Visibility};
use crate::diagnostics::nameres::{
    report_ambiguous_import, report_conflict, report_dyn_not_trait, report_not_found,
    report_private_item, report_self_unavailable,
};
use crate::diagnostics::spelling;
use crate::driver::source::SrcSpan;
use crate::nameres::res::PrimTy;
use crate::nameres::res::{LocalRes, Res, TyDefRes, TypeRes};
use crate::session::Session;

const CORE_PRELUDE_PATH: [&str; 2] = ["core", "prelude"];
const STD_PRELUDE_PATH: [&str; 2] = ["std", "prelude"];

/// At most this many nearby names are offered when a lookup fails.
const MAX_SUGGESTIONS: usize = 3;

/// Every primitive type, paired with its spelling.
const PRIMITIVE_TYPES: [(&str, PrimTy); 14] = [
    ("i8", PrimTy::I8),
    ("i16", PrimTy::I16),
    ("i32", PrimTy::I32),
    ("i64", PrimTy::I64),
    ("u8", PrimTy::U8),
    ("u16", PrimTy::U16),
    ("u32", PrimTy::U32),
    ("u64", PrimTy::U64),
    ("usize", PrimTy::Usize),
    ("f32", PrimTy::F32),
    ("f64", PrimTy::F64),
    ("bool", PrimTy::Bool),
    ("char", PrimTy::Char),
    ("str", PrimTy::Str),
];

enum SelfScope {
    Defined(TypeRes),
    Unresolved,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Namespace {
    Value,
    Type,
    Module,
}

pub struct SymbolTable<'ast> {
    session: &'ast Session,
    local_scopes: Vec<HashMap<Symbol, LocalRes>>,
    generic_scopes: Vec<HashMap<Symbol, TypeRes>>,
    self_scopes: Vec<SelfScope>,
    module_scopes: HashMap<NodeId, ModuleScope>,

    preludes: Vec<NodeId>,
    ast: &'ast Ast,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModuleBinding {
    Function(NodeId),
    Type(TyDefRes),
    Module(NodeId),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ScopedBinding {
    binding: ModuleBinding,
    visibility: Visibility,
}

fn reexported_visibility(import: Visibility, source: Visibility) -> Visibility {
    match (import, source) {
        (Visibility::Public, Visibility::Public) => Visibility::Public,
        _ => Visibility::Private,
    }
}

fn import_name(import: &Import) -> Ident {
    import.alias.unwrap_or(
        *import
            .path
            .segments
            .last()
            .expect("a path always has at least one segment"),
    )
}

enum ImportTarget {
    Type(TyDefRes, Visibility),
    Value(NodeId, Visibility),
    Module(NodeId, Visibility),
}

enum ImportFailure {
    Private,
    NotFound,
    Ambiguous,
}

enum ImportResolution {
    Target(ImportTarget),
    Failure(ImportFailure),
}

struct ModuleScope {
    bindings: HashMap<(Namespace, Symbol), ScopedBinding>,
}

impl ModuleScope {
    fn new() -> Self {
        Self {
            bindings: HashMap::new(),
        }
    }

    fn insert(
        &mut self,
        session: &Session,
        namespace: Namespace,
        name: Ident,
        binding: ModuleBinding,
        visibility: Visibility,
    ) {
        match self.bindings.entry((namespace, name.text)) {
            Entry::Occupied(_) => report_conflict(session, name),
            Entry::Vacant(e) => {
                e.insert(ScopedBinding {
                    binding,
                    visibility,
                });
            }
        }
    }

    fn insert_function(
        &mut self,
        session: &Session,
        name: Ident,
        id: NodeId,
        visibility: Visibility,
    ) {
        self.insert(
            session,
            Namespace::Value,
            name,
            ModuleBinding::Function(id),
            visibility,
        );
    }

    fn insert_type(
        &mut self,
        session: &Session,
        name: Ident,
        def: TyDefRes,
        visibility: Visibility,
    ) {
        self.insert(
            session,
            Namespace::Type,
            name,
            ModuleBinding::Type(def),
            visibility,
        );
    }

    fn insert_mod(&mut self, session: &Session, name: Ident, id: NodeId, visibility: Visibility) {
        self.insert(
            session,
            Namespace::Module,
            name,
            ModuleBinding::Module(id),
            visibility,
        );
    }
}

pub fn is_prim_ty(session: &Session, name: Symbol) -> Option<PrimTy> {
    PRIMITIVE_TYPES
        .iter()
        .find(|(spelling, _)| *spelling == session.resolve(name).as_ref())
        .map(|(_, ty)| *ty)
}

impl<'ast> SymbolTable<'ast> {
    pub fn new(session: &'ast Session, ast: &'ast Ast) -> Self {
        let mut table = Self::collect(session, ast);
        table.resolve_imports();
        table.preludes = table.find_preludes();
        table
    }

    //-------------------------------------------------------------------------

    #[allow(dead_code)]
    pub fn preludes(&self) -> &[NodeId] {
        &self.preludes
    }

    fn find_preludes(&self) -> Vec<NodeId> {
        [CORE_PRELUDE_PATH, STD_PRELUDE_PATH]
            .into_iter()
            .filter_map(|path| {
                let mut current = self.ast.root_id();
                for segment in path {
                    current = self.lookup_mod(current, self.session.intern(segment))?;
                }
                Some(current)
            })
            .collect()
    }

    //-------------------------------------------------------------------------

    pub fn collect(session: &'ast Session, ast: &'ast Ast) -> Self {
        let mut table = Self {
            session,
            local_scopes: Vec::new(),
            generic_scopes: Vec::new(),
            self_scopes: Vec::new(),
            module_scopes: HashMap::new(),
            preludes: Vec::new(),
            ast,
        };
        table.collect_module(ast.root_id());
        table
    }

    fn collect_module(&mut self, module_id: NodeId) {
        let module = self.ast.module(module_id);

        let mut scope = ModuleScope::new();
        for item in &module.items {
            match &item.kind {
                ItemKind::Function(f) => {
                    scope.insert_function(self.session, f.name, item.id, f.visibility)
                }
                ItemKind::Struct(s) => scope.insert_type(
                    self.session,
                    s.name,
                    TyDefRes::Struct(item.id),
                    s.visibility,
                ),
                ItemKind::Enum(e) => {
                    scope.insert_type(self.session, e.name, TyDefRes::Enum(item.id), e.visibility)
                }
                ItemKind::Trait(t) => {
                    scope.insert_type(self.session, t.name, TyDefRes::Trait(item.id), t.visibility)
                }
                // `impl` blocks are unnamed, so neither namespace can hold them.
                ItemKind::ImplBlock(_) => {}
                ItemKind::Error => {}
            }
        }

        // Recall that submodules come from `Module::children`, not `items`
        let children = module.children.clone();
        for &child_id in &children {
            let child = self.ast.module(child_id);
            let name = *child
                .path
                .segments
                .last()
                .expect("a module's path always has at least one segment");
            scope.insert_mod(self.session, name, child_id, Visibility::Public);
        }

        self.module_scopes.insert(module_id, scope);

        for &child_id in &children {
            self.collect_module(child_id);
        }
    }

    //-------------------------------------------------------------------------

    fn resolve_imports(&mut self) {
        let mut named = Vec::new();
        let mut globs = Vec::new();
        for module_id in self.ast.mod_ids() {
            for import in &self.ast.module(module_id).imports {
                if import.glob {
                    globs.push((module_id, import.clone()));
                } else {
                    named.push((module_id, import.clone()));
                }
            }
        }

        let mut resolved = vec![false; named.len()];
        loop {
            let mut progressed = false;
            for (index, (module_id, import)) in named.iter().enumerate() {
                if resolved[index] {
                    continue;
                }
                if let ImportResolution::Target(target) =
                    self.resolve_import_target(*module_id, import)
                {
                    self.apply_import_target(*module_id, import, target);
                    resolved[index] = true;
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
        for (index, (module_id, import)) in named.iter().enumerate() {
            if resolved[index] {
                continue;
            }
            match self.resolve_import_target(*module_id, import) {
                ImportResolution::Target(target) => {
                    self.apply_import_target(*module_id, import, target);
                }
                ImportResolution::Failure(failure) => self.report_import_failure(import, failure),
            }
        }

        let root = self.ast.root_id();
        let globs: Vec<(NodeId, Import, Option<NodeId>)> = globs
            .into_iter()
            .map(|(module_id, import)| {
                let source = self
                    .resolve_import_mod_path(module_id, root, &import.path)
                    .and_then(|(owner, id, visibility)| {
                        self.is_visible_from(module_id, owner, visibility)
                            .then_some(id)
                    });
                if source.is_none() {
                    let suggestions = self.suggest_import_names(&import.path);
                    report_not_found(
                        self.session,
                        *import
                            .path
                            .segments
                            .last()
                            .expect("a path always has at least one segment"),
                        &suggestions,
                    );
                }
                (module_id, import, source)
            })
            .collect();

        let mut reported = HashSet::new();
        loop {
            let mut changed = false;
            for (into, import, source) in &globs {
                if let Some(source) = source {
                    changed |= self.import_glob(*into, *source, import, &mut reported);
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn resolve_import_target(&self, importing_module: NodeId, import: &Import) -> ImportResolution {
        let root = self.ast.root_id();
        let mut private_hit = false;
        let type_res = self
            .resolve_import_type_path(importing_module, root, &import.path)
            .and_then(|(module, def, visibility)| {
                if self.is_visible_from(importing_module, module, visibility) {
                    Some((def, visibility))
                } else {
                    private_hit = true;
                    None
                }
            });
        let val_res = self
            .resolve_import_value_path(importing_module, root, &import.path)
            .and_then(|(module, id, visibility)| {
                if self.is_visible_from(importing_module, module, visibility) {
                    Some((id, visibility))
                } else {
                    private_hit = true;
                    None
                }
            });
        let mod_res = self
            .resolve_import_mod_path(importing_module, root, &import.path)
            .and_then(|(module, id, visibility)| {
                if self.is_visible_from(importing_module, module, visibility) {
                    Some((id, visibility))
                } else {
                    private_hit = true;
                    None
                }
            });

        match (type_res, val_res, mod_res) {
            (Some((def, source)), None, None) => ImportResolution::Target(ImportTarget::Type(
                def,
                reexported_visibility(import.visibility, source),
            )),
            (None, Some((id, source)), None) => ImportResolution::Target(ImportTarget::Value(
                id,
                reexported_visibility(import.visibility, source),
            )),
            (None, None, Some((id, source))) => ImportResolution::Target(ImportTarget::Module(
                id,
                reexported_visibility(import.visibility, source),
            )),
            (None, None, None) if private_hit => ImportResolution::Failure(ImportFailure::Private),
            (None, None, None) => ImportResolution::Failure(ImportFailure::NotFound),
            _ => ImportResolution::Failure(ImportFailure::Ambiguous),
        }
    }

    fn apply_import_target(
        &mut self,
        importing_module: NodeId,
        import: &Import,
        target: ImportTarget,
    ) {
        let name = import_name(import);
        let scope = self.module_scopes.get_mut(&importing_module).unwrap();
        match target {
            ImportTarget::Type(def, visibility) => {
                scope.insert_type(self.session, name, def, visibility)
            }
            ImportTarget::Value(id, visibility) => {
                scope.insert_function(self.session, name, id, visibility)
            }
            ImportTarget::Module(id, visibility) => {
                scope.insert_mod(self.session, name, id, visibility)
            }
        }
    }

    fn report_import_failure(&self, import: &Import, failure: ImportFailure) {
        let name = import_name(import);
        match failure {
            ImportFailure::Private => report_private_item(self.session, name),
            ImportFailure::NotFound => {
                let suggestions = self.suggest_import_names(&import.path);
                report_not_found(self.session, name, &suggestions);
            }
            ImportFailure::Ambiguous => report_ambiguous_import(self.session, name),
        }
    }

    fn import_glob(
        &mut self,
        into: NodeId,
        source: NodeId,
        import: &Import,
        reported: &mut HashSet<(NodeId, Symbol, Namespace)>,
    ) -> bool {
        let bindings = self
            .module_scopes
            .get(&source)
            .expect("every module in the tree has a scope by the time imports resolve")
            .bindings
            .clone();

        let mut changed = false;
        let ident = |text| Ident {
            text,
            span: import.span,
        };

        for ((namespace, text), entry) in bindings {
            if !self.is_visible_from(into, source, entry.visibility) {
                continue;
            }
            let existing = self
                .lookup_binding(into, namespace, text)
                .map(|existing| existing.binding);
            match existing {
                Some(existing) if existing == entry.binding => {}
                Some(_) => {
                    if reported.insert((into, text, namespace)) {
                        report_conflict(self.session, ident(text));
                    }
                }
                None => {
                    self.module_scopes.get_mut(&into).unwrap().insert(
                        self.session,
                        namespace,
                        ident(text),
                        entry.binding,
                        reexported_visibility(import.visibility, entry.visibility),
                    );
                    changed = true;
                }
            }
        }

        changed
    }

    fn resolve_import_value_path(
        &self,
        from: NodeId,
        base: NodeId,
        path: &Path,
    ) -> Option<(NodeId, NodeId, Visibility)> {
        let (name, modules) = path.segments.split_last()?;
        let module = self.walk_modules_from(from, base, modules)?;
        self.lookup_function_binding(module, name.text)
            .map(|(id, visibility)| (module, id, visibility))
    }

    fn resolve_import_type_path(
        &self,
        from: NodeId,
        base: NodeId,
        path: &Path,
    ) -> Option<(NodeId, TyDefRes, Visibility)> {
        let (name, modules) = path.segments.split_last()?;
        let module = self.walk_modules_from(from, base, modules)?;
        self.lookup_type_binding(module, name.text)
            .map(|(def, visibility)| (module, def, visibility))
    }

    fn resolve_import_mod_path(
        &self,
        from: NodeId,
        base: NodeId,
        path: &Path,
    ) -> Option<(NodeId, NodeId, Visibility)> {
        let (name, modules) = path.segments.split_last()?;
        let module = self.walk_modules_from(from, base, modules)?;
        self.lookup_mod_binding(module, name.text)
            .map(|(id, visibility)| (module, id, visibility))
    }

    //-------------------------------------------------------------------------

    /// Returns the module chain startin from `from` up to the root module
    fn module_chain(&self, from: NodeId) -> Vec<NodeId> {
        let mut chain = Vec::new();
        let mut current = Some(from);
        while let Some(module) = current {
            chain.push(module);
            current = self.ast.parent(module);
        }
        chain
    }

    /// Searches through the module chain starting from `from` up to the root
    /// module using the lookup predicate `lookup`
    fn in_module_chain<T>(&self, from: NodeId, lookup: impl Fn(NodeId) -> Option<T>) -> Option<T> {
        self.module_chain(from)
            .into_iter()
            .chain(self.preludes.iter().copied())
            .find_map(lookup)
    }

    //-------------------------------------------------------------------------

    /// Looks up `path` in the value namespace, resolving a leading local or parameter when the path
    /// has no prefix. Returns the resolved `Res` if it is found, `None` otherwise.
    pub fn probe_value_path(&self, from: NodeId, path: &Path) -> Option<Res> {
        let (last, prefix) = path.segments.split_last()?;

        if prefix.is_empty()
            && let Some(local) = self.lookup_local(last.text)
        {
            return Some(Res::Local(local));
        }

        self.in_module_chain(from, |base| {
            let module = self.walk_modules_from(from, base, prefix)?;
            let (id, visibility) = self.lookup_function_binding(module, last.text)?;
            self.is_visible_from(from, module, visibility)
                .then_some(Res::Function(id))
        })
    }

    /// Looks up `path` as a static method of the type its prefix names, such as the `empty` in
    /// `String::empty`. Returns the method's own node when the type declares one.
    pub fn probe_associated_function(&self, from: NodeId, path: &Path) -> Option<NodeId> {
        let (last, prefix) = path.segments.split_last()?;
        if prefix.is_empty() {
            return None;
        }

        let prefix_path = Path {
            segments: prefix.to_vec(),
        };
        let TypeRes::Def(def) = self.probe_type_path(from, &prefix_path)? else {
            return None;
        };

        for module_id in self.ast.mod_ids() {
            let module = self.ast.module(module_id);
            for item in &module.items {
                let ItemKind::ImplBlock(impl_block) = &item.kind else {
                    continue;
                };
                let TyKind::Path {
                    path: self_path, ..
                } = &impl_block.self_ty.kind
                else {
                    continue;
                };
                let Some(TypeRes::Def(impl_def)) = self.probe_type_path(module_id, self_path)
                else {
                    continue;
                };
                if impl_def != def {
                    continue;
                }

                for method in &impl_block.methods {
                    if method.self_param.is_some() || method.name.text != last.text {
                        continue;
                    }
                    if !self.is_visible_from(from, module_id, method.visibility) {
                        continue;
                    }
                    return Some(method.id);
                }
            }
        }
        None
    }

    /// Looks up [`path`] in the type namespace
    /// Returns Res::Type if it is found, None otherwise
    pub fn probe_type_path(&self, from: NodeId, path: &Path) -> Option<TypeRes> {
        let (last, prefix) = path.segments.split_last()?;

        if prefix.is_empty() {
            if let Some(prim) = is_prim_ty(self.session, last.text) {
                return Some(TypeRes::Prim(prim));
            }
            if let Some(generic) = self.lookup_generic(last.text) {
                return Some(generic);
            }
        }

        self.in_module_chain(from, |base| {
            let module = self.walk_modules_from(from, base, prefix)?;
            let (def, visibility) = self.lookup_type_binding(module, last.text)?;
            self.is_visible_from(from, module, visibility)
                .then_some(TypeRes::Def(def))
        })
    }

    /// Looks up [`path`] in the type namespace
    /// Returns Res::Type if it is found. Otherwise, a diagnostics is reported
    pub fn lookup_type_path(&self, from: NodeId, path: &Path) -> Res {
        let last = *path
            .segments
            .last()
            .expect("a path always has at least one segment");

        match self.probe_type_path(from, path) {
            Some(ty) => Res::Type(ty),
            None => {
                let suggestions = self.suggest_type_names(from, path);
                report_not_found(self.session, last, &suggestions);
                Res::Err
            }
        }
    }

    pub fn lookup_self_res(&self, span: SrcSpan) -> Res {
        match self.self_scopes.last() {
            Some(SelfScope::Defined(ty)) => Res::SelfTy(*ty),
            Some(SelfScope::Unresolved) => Res::Err,
            None => {
                report_self_unavailable(self.session, span);
                Res::Err
            }
        }
    }

    /// We special case this since the type for a `dyn T` must be a Trait
    pub fn lookup_dyn_path(&self, from: NodeId, path: &Path) -> Res {
        match self.lookup_type_path(from, path) {
            Res::Type(ty @ TypeRes::Def(TyDefRes::Trait(_))) => Res::Type(ty),
            Res::Err => Res::Err,
            _ => {
                report_dyn_not_trait(self.session, path.span());
                Res::Err
            }
        }
    }

    //-------------------------------------------------------------------------

    /// Returns spellings close to the last segment of `path`, for a value lookup that failed from
    /// `from`.
    pub fn suggest_value_names(&self, from: NodeId, path: &Path) -> Vec<String> {
        let Some(written) = self.last_segment_text(path) else {
            return Vec::new();
        };
        let candidates = self.value_candidate_names(from, path);
        spelling::nearest_names(
            written.as_ref(),
            candidates.iter().map(String::as_str),
            MAX_SUGGESTIONS,
        )
    }

    /// Returns spellings close to the last segment of `path`, for a type lookup that failed from
    /// `from`.
    pub fn suggest_type_names(&self, from: NodeId, path: &Path) -> Vec<String> {
        let Some(written) = self.last_segment_text(path) else {
            return Vec::new();
        };
        let candidates = self.type_candidate_names(from, path);
        spelling::nearest_names(
            written.as_ref(),
            candidates.iter().map(String::as_str),
            MAX_SUGGESTIONS,
        )
    }

    /// Returns spellings close to the last segment of `path`, for an import that named nothing in
    /// any namespace. Imports resolve from the crate root.
    pub fn suggest_import_names(&self, path: &Path) -> Vec<String> {
        let Some(written) = self.last_segment_text(path) else {
            return Vec::new();
        };
        let candidates = self.import_candidate_names(path);
        spelling::nearest_names(
            written.as_ref(),
            candidates.iter().map(String::as_str),
            MAX_SUGGESTIONS,
        )
    }

    //-------------------------------------------------------------------------

    fn lookup_binding(
        &self,
        module: NodeId,
        namespace: Namespace,
        name: Symbol,
    ) -> Option<ScopedBinding> {
        self.module_scopes
            .get(&module)?
            .bindings
            .get(&(namespace, name))
            .copied()
    }

    fn lookup_function_binding(
        &self,
        module: NodeId,
        name: Symbol,
    ) -> Option<(NodeId, Visibility)> {
        let entry = self.lookup_binding(module, Namespace::Value, name)?;
        match entry.binding {
            ModuleBinding::Function(id) => Some((id, entry.visibility)),
            _ => None,
        }
    }

    fn lookup_type_binding(&self, module: NodeId, name: Symbol) -> Option<(TyDefRes, Visibility)> {
        let entry = self.lookup_binding(module, Namespace::Type, name)?;
        match entry.binding {
            ModuleBinding::Type(def) => Some((def, entry.visibility)),
            _ => None,
        }
    }

    fn lookup_mod_binding(&self, module: NodeId, name: Symbol) -> Option<(NodeId, Visibility)> {
        let entry = self.lookup_binding(module, Namespace::Module, name)?;
        match entry.binding {
            ModuleBinding::Module(id) => Some((id, entry.visibility)),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn lookup_function(&self, module: NodeId, name: Symbol) -> Option<NodeId> {
        self.lookup_function_binding(module, name).map(|(id, _)| id)
    }

    #[cfg(test)]
    pub fn lookup_type(&self, module: NodeId, name: Symbol) -> Option<TyDefRes> {
        self.lookup_type_binding(module, name).map(|(def, _)| def)
    }

    pub fn lookup_mod(&self, module: NodeId, name: Symbol) -> Option<NodeId> {
        self.lookup_mod_binding(module, name).map(|(id, _)| id)
    }

    //-------------------------------------------------------------------------

    fn is_visible_from(&self, from: NodeId, owner: NodeId, visibility: Visibility) -> bool {
        match visibility {
            Visibility::Public => true,
            Visibility::Private => self.module_chain(from).contains(&owner),
        }
    }

    fn walk_modules_from(&self, from: NodeId, base: NodeId, segments: &[Ident]) -> Option<NodeId> {
        let mut current = base;
        for segment in segments {
            let (next, visibility) = self.lookup_mod_binding(current, segment.text)?;
            if !self.is_visible_from(from, current, visibility) {
                return None;
            }
            current = next;
        }
        Some(current)
    }

    //-------------------------------------------------------------------------

    /// Returns the names a failed value lookup of `path` from `from` could have found.
    fn value_candidate_names(&self, from: NodeId, path: &Path) -> Vec<String> {
        let Some((_, prefix)) = path.segments.split_last() else {
            return Vec::new();
        };
        if !prefix.is_empty() {
            return self.prefix_module_names(from, prefix, Namespace::Value);
        }

        let mut names: Vec<String> = self
            .local_scopes
            .iter()
            .flat_map(|scope| {
                scope
                    .keys()
                    .map(|name| self.session.resolve(*name).to_string())
            })
            .collect();
        names.extend(self.module_chain_names(from, Namespace::Value));
        names
    }

    /// Returns the names a failed type lookup of `path` from `from` could have found.
    fn type_candidate_names(&self, from: NodeId, path: &Path) -> Vec<String> {
        let Some((_, prefix)) = path.segments.split_last() else {
            return Vec::new();
        };
        if !prefix.is_empty() {
            return self.prefix_module_names(from, prefix, Namespace::Type);
        }

        let mut names: Vec<String> = self
            .generic_scopes
            .iter()
            .flat_map(|scope| {
                scope
                    .keys()
                    .map(|name| self.session.resolve(*name).to_string())
            })
            .collect();
        names.extend(
            PRIMITIVE_TYPES
                .iter()
                .map(|(spelling, _)| (*spelling).to_owned()),
        );
        names.extend(self.module_chain_names(from, Namespace::Type));
        names
    }

    /// Returns the names a failed import of `path` could have found, across every namespace.
    fn import_candidate_names(&self, path: &Path) -> Vec<String> {
        let Some((_, prefix)) = path.segments.split_last() else {
            return Vec::new();
        };
        let root = self.ast.root_id();
        let mut names = self.prefix_module_names(root, prefix, Namespace::Value);
        names.extend(self.prefix_module_names(root, prefix, Namespace::Type));
        names.extend(self.prefix_module_names(root, prefix, Namespace::Module));
        names
    }

    /// Returns the names `namespace` binds in the module `prefix` resolves to, searching the module
    /// chain from `from` as a lookup does.
    fn prefix_module_names(
        &self,
        from: NodeId,
        prefix: &[Ident],
        namespace: Namespace,
    ) -> Vec<String> {
        match self.in_module_chain(from, |base| self.walk_modules_from(from, base, prefix)) {
            Some(module) => self.module_names(from, module, namespace),
            None => Vec::new(),
        }
    }

    /// Returns the names `namespace` binds in every module visible from `from`, and in the prelude.
    fn module_chain_names(&self, from: NodeId, namespace: Namespace) -> Vec<String> {
        self.module_chain(from)
            .into_iter()
            .chain(self.preludes.iter().copied())
            .flat_map(|module| self.module_names(from, module, namespace))
            .collect()
    }

    /// Returns the names `namespace` binds in `module`, dropping those not visible from `from`.
    fn module_names(&self, from: NodeId, module: NodeId, namespace: Namespace) -> Vec<String> {
        let Some(scope) = self.module_scopes.get(&module) else {
            return Vec::new();
        };
        scope
            .bindings
            .iter()
            .filter(|((bound_namespace, _), _)| *bound_namespace == namespace)
            .filter(|(_, entry)| self.is_visible_from(from, module, entry.visibility))
            .map(|((_, name), _)| self.session.resolve(*name).to_string())
            .collect()
    }

    fn last_segment_text(&self, path: &Path) -> Option<crate::ast::interner::Resolved> {
        path.segments
            .last()
            .map(|segment| self.session.resolve(segment.text))
    }

    //-------------------------------------------------------------------------

    pub fn push_scope(&mut self) {
        self.local_scopes.push(HashMap::new());
    }

    pub fn pop_scope(&mut self) {
        self.local_scopes
            .pop()
            .expect("pop_scope called without a matching push_scope");
    }

    pub fn insert_local(&mut self, name: Ident, local: LocalRes) {
        self.local_scopes
            .last_mut()
            .expect("insert_local requires an open scope")
            .insert(name.text, local);
    }

    pub fn lookup_local(&self, name: Symbol) -> Option<LocalRes> {
        self.local_scopes
            .iter()
            .rev()
            .find_map(|s| s.get(&name).copied())
    }

    //-------------------------------------------------------------------------

    pub fn push_generics(&mut self) {
        self.generic_scopes.push(HashMap::new());
    }

    pub fn pop_generics(&mut self) {
        self.generic_scopes
            .pop()
            .expect("pop_generics called without a matching push_generics");
    }

    pub fn insert_generic(&mut self, name: Symbol, ty: TypeRes) {
        self.generic_scopes
            .last_mut()
            .expect("insert_generic requires an open generic scope")
            .insert(name, ty);
    }

    pub fn lookup_generic(&self, name: Symbol) -> Option<TypeRes> {
        self.generic_scopes
            .iter()
            .rev()
            .find_map(|s| s.get(&name).copied())
    }

    pub fn lookup_generic_locally(&self, name: Symbol) -> Option<TypeRes> {
        self.generic_scopes.last()?.get(&name).copied()
    }

    //-------------------------------------------------------------------------

    pub fn insert_self(&mut self, ty: TypeRes) {
        self.self_scopes.push(SelfScope::Defined(ty));
    }

    /// This is used for cases where due to a program error, a Self does not exist.
    /// For example, an `impl` block whose `adt_path` is unresolved
    pub fn insert_self_unresolved(&mut self) {
        self.self_scopes.push(SelfScope::Unresolved);
    }

    pub fn pop_self(&mut self) {
        self.self_scopes
            .pop()
            .expect("pop_self called without a matching self scope");
    }

    /// Returns the current self entry if present and None if not
    #[cfg(test)]
    pub fn lookup_self(&self) -> Option<TypeRes> {
        match self.self_scopes.last() {
            Some(SelfScope::Defined(ty)) => Some(*ty),
            _ => None,
        }
    }
}
