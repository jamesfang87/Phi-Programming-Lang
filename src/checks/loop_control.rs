use crate::ast::Symbol;
use crate::diagnostics::typeck::expr::{
    report_break_outside_loop, report_continue_outside_loop, report_unknown_loop_label,
};
use crate::hir::visit::{self, Visitor};
use crate::hir::{ExprKind, Hir, HirId, StmtKind};
use crate::session::Session;

pub fn check(session: &Session, hir: &Hir) {
    let mut checker = LoopControl {
        session,
        hir,
        loop_labels: Vec::new(),
    };
    for def_id in hir.def_ids() {
        if let Some(block) = super::body_block(hir, def_id) {
            checker.visit_block(block);
        }
    }
}

struct LoopControl<'hir, 'a> {
    session: &'a Session,
    hir: &'hir Hir,
    loop_labels: Vec<Option<Symbol>>,
}

impl<'hir> Visitor<'hir> for LoopControl<'hir, '_> {
    fn hir(&self) -> &'hir Hir {
        self.hir
    }

    fn visit_stmt(&mut self, id: HirId) {
        match &self.hir.stmt(id).kind {
            StmtKind::Break { label, .. } => {
                self.check_target(*label, id, LoopTarget::Break);
            }
            StmtKind::Continue { label } => {
                self.check_target(*label, id, LoopTarget::Continue);
            }
            _ => visit::walk_stmt(self, id),
        }
    }

    fn visit_expr(&mut self, id: HirId) {
        let (label, block) = match &self.hir.expr(id).kind {
            ExprKind::Loop { label, block, .. } => (label.map(|l| l.text), *block),
            _ => {
                visit::walk_expr(self, id);
                return;
            }
        };

        self.loop_labels.push(label);
        self.visit_block(block.into());
        self.loop_labels.pop();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoopTarget {
    Break,
    Continue,
}

impl LoopControl<'_, '_> {
    fn check_target(&mut self, label: Option<crate::ast::Ident>, id: HirId, target: LoopTarget) {
        let span = self.hir.stmt(id).span;
        match label {
            Some(label) => {
                let found = self
                    .loop_labels
                    .iter()
                    .rev()
                    .any(|candidate| *candidate == Some(label.text));
                if !found {
                    report_unknown_loop_label(self.session, label);
                }
            }
            None if self.loop_labels.is_empty() => match target {
                LoopTarget::Break => report_break_outside_loop(self.session, span),
                LoopTarget::Continue => report_continue_outside_loop(self.session, span),
            },
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{lower_to_hir, session};

    #[test]
    fn break_and_continue_inside_a_loop_are_accepted() {
        let hir = lower_to_hir(
            "fun f() {
                 while true { break; }
                 while true { continue; }
             }",
        );
        session().clear_diagnostics();

        check(session(), &hir);

        assert!(session().messages().is_empty());
    }

    #[test]
    fn break_outside_a_loop_is_reported() {
        let hir = lower_to_hir("fun f() { break; }");
        session().clear_diagnostics();

        check(session(), &hir);

        assert_eq!(session().messages(), ["`break` outside a loop"]);
    }

    #[test]
    fn continue_outside_a_loop_is_reported() {
        let hir = lower_to_hir("fun f() { continue; }");
        session().clear_diagnostics();

        check(session(), &hir);

        assert_eq!(session().messages(), ["`continue` outside a loop"]);
    }

    #[test]
    fn a_labeled_jump_to_an_enclosing_loop_is_accepted() {
        let hir = lower_to_hir(
            "fun f() {
                 'outer: while true {
                     while true { break 'outer; }
                 }
                 'again: for x in xs {
                     while true { continue 'again; }
                 }
             }",
        );
        session().clear_diagnostics();

        check(session(), &hir);

        assert!(session().messages().is_empty());
    }

    #[test]
    fn a_jump_to_an_unknown_label_is_reported() {
        let hir = lower_to_hir("fun f() { while true { break 'missing; } }");
        session().clear_diagnostics();

        check(session(), &hir);

        assert_eq!(
            session().messages(),
            ["no loop labeled `'missing` is in scope"]
        );
    }
}
