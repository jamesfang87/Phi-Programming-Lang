use std::collections::{HashMap, HashSet};

use crate::ast::{Ident, Symbol};
use crate::driver::cli::Mode;
use crate::driver::source::SrcSpan;
use crate::hir::{DefId, Hir, HirId};
use crate::mir::lower::LoweringTask;
use crate::mir::{
    AnyMode, BasicBlock, BasicBlockData, Body, BodyKind, Local, LocalDecl, Place, Statement,
    StatementId, StatementKind, Terminator, TerminatorKind,
};
use crate::session::Session;
use crate::typeck::results::{CopyFacts, TypeResolutions};
use crate::typeck::ty::Ty;
use crate::typeck::ty::ctx::TyCtx;

#[derive(Clone, Copy, Debug)]
pub(super) enum ExitObligation {
    StorageDead(Local),

    RunDeferred(HirId),
}

struct LoopCtx {
    label: Option<Symbol>,
    break_target: BasicBlock,
    continue_target: BasicBlock,
    scope_depth: usize,
}

struct BlockBuilder {
    statements: Vec<Statement>,
    terminator: Option<Terminator>,
}

struct BodyBuilder {
    local_decls: Vec<LocalDecl>,
    blocks: Vec<BlockBuilder>,
    current: BasicBlock,
    next_stmt_id: usize,
}

impl BodyBuilder {
    fn new() -> Self {
        BodyBuilder {
            local_decls: Vec::new(),
            blocks: Vec::new(),
            current: BasicBlock::from_usize(0),
            next_stmt_id: 0,
        }
    }

    fn new_local(&mut self, ty: Ty, name: Option<Ident>, span: SrcSpan) -> Local {
        let local = Local::from_usize(self.local_decls.len());
        self.local_decls.push(LocalDecl { ty, name, span });
        local
    }

    fn local_decl_span(&self, local: Local) -> SrcSpan {
        self.local_decls[local.index()].span
    }

    fn new_block(&mut self) -> BasicBlock {
        let block = BasicBlock::from_usize(self.blocks.len());
        self.blocks.push(BlockBuilder {
            statements: Vec::new(),
            terminator: None,
        });
        block
    }

    fn current_block(&self) -> BasicBlock {
        self.current
    }

    fn switch_to(&mut self, block: BasicBlock) {
        self.current = block;
    }

    fn push_stmt(&mut self, kind: StatementKind, span: SrcSpan) {
        let id = StatementId::from_usize(self.next_stmt_id);
        self.next_stmt_id += 1;
        self.blocks[self.current.index()]
            .statements
            .push(Statement { id, kind, span });
    }

    fn set_terminator(&mut self, kind: TerminatorKind, span: SrcSpan) {
        let block = &mut self.blocks[self.current.index()];
        assert!(
            block.terminator.is_none(),
            "mir::lower: block {:?} was given a terminator twice",
            self.current
        );
        block.terminator = Some(Terminator { kind, span });
    }
}

struct LowerScopes {
    loop_stack: Vec<LoopCtx>,
    block_scopes: Vec<Vec<ExitObligation>>,
}

impl LowerScopes {
    fn new() -> Self {
        LowerScopes {
            loop_stack: Vec::new(),
            block_scopes: Vec::new(),
        }
    }

    fn push_loop(
        &mut self,
        label: Option<Symbol>,
        break_target: BasicBlock,
        continue_target: BasicBlock,
    ) {
        self.loop_stack.push(LoopCtx {
            label,
            break_target,
            continue_target,
            scope_depth: self.block_scopes.len(),
        });
    }

    fn pop_loop(&mut self) {
        self.loop_stack
            .pop()
            .expect("mir::lower: pop_loop with no loop on the stack");
    }

    fn break_target(&self, label: Option<Symbol>) -> Option<(BasicBlock, usize)> {
        let loop_ctx = self.loop_for(label)?;
        Some((loop_ctx.break_target, loop_ctx.scope_depth))
    }

    fn continue_target(&self, label: Option<Symbol>) -> Option<(BasicBlock, usize)> {
        let loop_ctx = self.loop_for(label)?;
        Some((loop_ctx.continue_target, loop_ctx.scope_depth))
    }

    fn loop_for(&self, label: Option<Symbol>) -> Option<&LoopCtx> {
        match label {
            Some(label) => self
                .loop_stack
                .iter()
                .rev()
                .find(|loop_ctx| loop_ctx.label == Some(label)),
            None => self.loop_stack.last(),
        }
    }

    fn push_block_scope(&mut self) {
        self.block_scopes.push(Vec::new());
    }

    fn register_exit_obligation(&mut self, obligation: ExitObligation) {
        self.block_scopes
            .last_mut()
            .expect("mir::lower: register_exit_obligation with no open block scope")
            .push(obligation);
    }

    fn peek_block_scope(&self) -> Vec<ExitObligation> {
        self.block_scopes
            .last()
            .map(|scope| scope.iter().rev().copied().collect())
            .unwrap_or_default()
    }

    fn take_deferred_obligation(&mut self, expr_id: HirId) -> Option<(usize, usize)> {
        for scope_index in (0..self.block_scopes.len()).rev() {
            let position = self.block_scopes[scope_index]
                .iter()
                .position(|obligation| {
                    matches!(obligation, ExitObligation::RunDeferred(id) if *id == expr_id)
                });
            if let Some(position) = position {
                self.block_scopes[scope_index].remove(position);
                return Some((scope_index, position));
            }
        }
        None
    }

    fn restore_deferred_obligation(&mut self, expr_id: HirId, location: Option<(usize, usize)>) {
        let Some((scope_index, position)) = location else {
            return;
        };
        let Some(scope) = self.block_scopes.get_mut(scope_index) else {
            return;
        };
        let position = position.min(scope.len());
        scope.insert(position, ExitObligation::RunDeferred(expr_id));
    }

    fn pop_block_scope(&mut self) -> Vec<ExitObligation> {
        let scope = self
            .block_scopes
            .pop()
            .expect("mir::lower: pop_block_scope with no open block scope");
        scope.into_iter().rev().collect()
    }

    fn obligations_since(&self, since_depth: usize) -> Vec<ExitObligation> {
        let mut out = Vec::new();
        for scope in self.block_scopes[since_depth..].iter().rev() {
            out.extend(scope.iter().rev().copied());
        }
        out
    }

    fn obligations_for_return(&self) -> Vec<ExitObligation> {
        self.obligations_since(0)
    }
}

pub(crate) struct LoweredBody {
    pub(crate) body: Body,
    pub(crate) discovered: Vec<LoweringTask>,
}

pub(crate) struct BodyLowerCtx<'a> {
    pub(crate) session: &'a Session,
    pub(crate) hir: &'a Hir,
    pub(crate) tcx: &'a mut TyCtx,
    pub(crate) types: &'a TypeResolutions,
    pub(crate) copies: &'a mut CopyFacts,
    pub(crate) mode: Mode,
    pub(crate) def_id: DefId,
    pub(crate) any_mode: Option<AnyMode>,

    pub(crate) kind: BodyKind,
    pub(crate) generics: Vec<HirId>,

    builder: BodyBuilder,
    hir_locals: HashMap<HirId, Place>,
    scopes: LowerScopes,

    discovered: Vec<LoweringTask>,

    coerced: HashSet<HirId>,
}

impl<'a> BodyLowerCtx<'a> {
    pub(crate) fn take_discovered(&mut self) -> Vec<LoweringTask> {
        std::mem::take(&mut self.discovered)
    }

    pub(crate) fn is_coerced(&self, id: HirId) -> bool {
        self.coerced.contains(&id)
    }

    pub(crate) fn mark_coerced(&mut self, id: HirId) {
        self.coerced.insert(id);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        session: &'a Session,
        hir: &'a Hir,
        tcx: &'a mut TyCtx,
        types: &'a TypeResolutions,
        copies: &'a mut CopyFacts,
        mode: Mode,
        def_id: DefId,
        any_mode: Option<AnyMode>,
    ) -> Self {
        let mut ctx = BodyLowerCtx {
            session,
            hir,
            tcx,
            types,
            copies,
            mode,
            def_id,
            any_mode,
            kind: BodyKind::Function,
            generics: Vec::new(),
            builder: BodyBuilder::new(),
            hir_locals: HashMap::new(),
            scopes: LowerScopes::new(),
            discovered: Vec::new(),
            coerced: HashSet::new(),
        };
        let entry = ctx.new_block();
        ctx.builder.switch_to(entry);
        ctx
    }

    pub(crate) fn new_local(&mut self, ty: Ty, name: Option<Ident>, span: SrcSpan) -> Local {
        self.builder.new_local(ty, name, span)
    }

    pub(crate) fn new_temp(&mut self, ty: Ty, span: SrcSpan) -> Local {
        let local = self.new_local(ty, None, span);
        self.push_stmt(StatementKind::StorageLive(local), span);
        self.register_exit_obligation(ExitObligation::StorageDead(local));
        local
    }

    pub(crate) fn bind_local(&mut self, id: impl Into<HirId>, local: Local) {
        let id = id.into();
        self.hir_locals.insert(id, Place::from_local(local));
    }

    pub(crate) fn bind_place(&mut self, id: impl Into<HirId>, place: Place) {
        let id = id.into();
        self.hir_locals.insert(id, place);
    }

    pub(crate) fn place_for(&self, id: impl Into<HirId>) -> Place {
        let id = id.into();
        self.hir_locals
            .get(&id)
            .unwrap_or_else(|| panic!("mir::lower: no place bound for {id:?}"))
            .clone()
    }

    pub(crate) fn local_decl_span(&self, local: Local) -> SrcSpan {
        self.builder.local_decl_span(local)
    }

    pub(crate) fn new_block(&mut self) -> BasicBlock {
        self.builder.new_block()
    }

    pub(crate) fn current_block(&self) -> BasicBlock {
        self.builder.current_block()
    }

    pub(crate) fn switch_to(&mut self, block: BasicBlock) {
        self.builder.switch_to(block);
    }

    pub(crate) fn push_stmt(&mut self, kind: StatementKind, span: SrcSpan) {
        self.builder.push_stmt(kind, span);
    }

    pub(crate) fn set_terminator(&mut self, kind: TerminatorKind, span: SrcSpan) {
        self.builder.set_terminator(kind, span);
    }

    pub(crate) fn push_loop(
        &mut self,
        label: Option<Symbol>,
        break_target: BasicBlock,
        continue_target: BasicBlock,
    ) {
        self.scopes.push_loop(label, break_target, continue_target);
    }

    pub(crate) fn pop_loop(&mut self) {
        self.scopes.pop_loop();
    }

    pub(crate) fn break_target(&self, label: Option<Symbol>) -> Option<(BasicBlock, usize)> {
        self.scopes.break_target(label)
    }

    pub(crate) fn continue_target(&self, label: Option<Symbol>) -> Option<(BasicBlock, usize)> {
        self.scopes.continue_target(label)
    }

    pub(crate) fn push_block_scope(&mut self) {
        self.scopes.push_block_scope();
    }

    pub(crate) fn register_exit_obligation(&mut self, obligation: ExitObligation) {
        self.scopes.register_exit_obligation(obligation);
    }

    pub(crate) fn peek_block_scope(&self) -> Vec<ExitObligation> {
        self.scopes.peek_block_scope()
    }

    pub(crate) fn take_deferred_obligation(&mut self, expr_id: HirId) -> Option<(usize, usize)> {
        self.scopes.take_deferred_obligation(expr_id)
    }

    pub(crate) fn restore_deferred_obligation(
        &mut self,
        expr_id: HirId,
        location: Option<(usize, usize)>,
    ) {
        self.scopes.restore_deferred_obligation(expr_id, location);
    }

    pub(crate) fn pop_block_scope(&mut self) -> Vec<ExitObligation> {
        self.scopes.pop_block_scope()
    }

    pub(crate) fn obligations_since(&self, since_depth: usize) -> Vec<ExitObligation> {
        self.scopes.obligations_since(since_depth)
    }

    pub(crate) fn obligations_for_return(&self) -> Vec<ExitObligation> {
        self.scopes.obligations_for_return()
    }

    pub(crate) fn discover(&mut self, task: LoweringTask) {
        self.discovered.push(task);
    }

    pub(crate) fn finish(&mut self, arg_count: usize, span: SrcSpan) -> Body {
        assert!(
            self.scopes.block_scopes.is_empty(),
            "mir::lower: {:?} finished with {} block scope(s) still open",
            self.def_id,
            self.scopes.block_scopes.len()
        );
        let def_id = self.def_id;
        let basic_blocks = std::mem::take(&mut self.builder.blocks)
            .into_iter()
            .enumerate()
            .map(|(index, block)| BasicBlockData {
                statements: block.statements,
                terminator: block.terminator.unwrap_or_else(|| {
                    panic!("mir::lower: block {index} in {def_id:?} was never given a terminator")
                }),
            })
            .collect();
        Body {
            def_id,
            kind: self.kind,
            basic_blocks,
            local_decls: std::mem::take(&mut self.builder.local_decls),
            param_count: arg_count,
            generics: std::mem::take(&mut self.generics),
            span,
        }
    }

    pub(crate) fn lower_task(&mut self, task: LoweringTask) -> LoweredBody {
        let body = self.lower_item(task);
        let discovered = self.take_discovered();
        LoweredBody { body, discovered }
    }
}
