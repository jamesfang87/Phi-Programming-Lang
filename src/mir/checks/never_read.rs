use std::collections::HashSet;
use std::ops::{Deref, DerefMut};

use crate::ast::Ident;
use crate::diagnostics::mir::never_read::{report_parameter_never_read, report_value_never_read};
use crate::driver::source::SrcSpan;
use crate::mir::{
    BasicBlock, Body, Local, Operand, Place, Rvalue, Statement, StatementKind, Terminator,
    TerminatorKind, checks::lattice, lower::Mir,
};
use crate::session::Session;

#[derive(Clone, Default, PartialEq, Eq)]
struct LiveLocals(HashSet<Local>);

impl Deref for LiveLocals {
    type Target = HashSet<Local>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for LiveLocals {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl FromIterator<Local> for LiveLocals {
    fn from_iter<I: IntoIterator<Item = Local>>(iter: I) -> Self {
        LiveLocals(iter.into_iter().collect())
    }
}

type Lattice = lattice::Lattice<BasicBlock, LiveLocals>;

#[derive(Clone, Copy)]
enum NeverReadKind {
    Parameter,
    Value,
}

struct NeverReadWarning {
    span: SrcSpan,
    name: Ident,
    kind: NeverReadKind,
}

pub fn check(session: &Session, mir: &Mir) {
    for body in mir.bodies.values() {
        check_body(session, body);
    }
}

fn check_body(session: &Session, body: &Body) {
    let tracked: Vec<bool> = body
        .local_decls
        .iter()
        .map(|decl| decl.name.is_some())
        .collect();
    let live_states = solve_fixed_point(body);
    let warnings = collect_warnings(session, body, &tracked, &live_states);
    emit_warnings(session, warnings);
}

fn meet_live(_current: &LiveLocals, successor_states: &[&LiveLocals]) -> LiveLocals {
    successor_states
        .iter()
        .flat_map(|state| state.iter().copied())
        .collect()
}

fn solve_fixed_point(body: &Body) -> Lattice {
    lattice::solve_backward(
        body,
        LiveLocals::default(),
        LiveLocals::default(),
        meet_live,
        |exit, _id, block| {
            let mut live = exit.clone();
            mark_terminator_reads(&mut live, &block.terminator);
            for stmt in block.statements.iter().rev() {
                apply_statement(&mut live, stmt);
            }
            live
        },
    )
}

fn collect_warnings(
    session: &Session,
    body: &Body,
    tracked: &[bool],
    live_states: &Lattice,
) -> Vec<NeverReadWarning> {
    let mut warnings = Vec::new();

    let entry_live = live_states
        .entry(BasicBlock::START_BLOCK)
        .expect("every block's entry is given above");
    for (index, &is_tracked) in tracked
        .iter()
        .enumerate()
        .take(body.param_count + 1)
        .skip(1)
    {
        if !is_tracked {
            continue;
        }
        let local = Local::from_usize(index);
        if !entry_live.contains(&local)
            && let Some(name) = resolve_reported_name(session, body, local)
        {
            warnings.push(NeverReadWarning {
                span: body.local_decls[index].span,
                name,
                kind: NeverReadKind::Parameter,
            });
        }
    }

    for (index, block) in body.basic_blocks.iter().enumerate() {
        let id = BasicBlock::from_usize(index);
        let mut live = live_states
            .exit(id)
            .expect("every block's exit is given above")
            .clone();
        check_terminator(
            session,
            &live,
            tracked,
            body,
            &block.terminator,
            &mut warnings,
        );
        mark_terminator_reads(&mut live, &block.terminator);
        for stmt in block.statements.iter().rev() {
            check_statement(session, &live, tracked, body, stmt, &mut warnings);
            apply_statement(&mut live, stmt);
        }
    }

    warnings
}

fn emit_warnings(session: &Session, mut warnings: Vec<NeverReadWarning>) {
    warnings.sort_by_key(|warning| warning.span.begin());
    for warning in warnings {
        match warning.kind {
            NeverReadKind::Parameter => {
                report_parameter_never_read(session, warning.name, warning.span)
            }
            NeverReadKind::Value => report_value_never_read(session, warning.name, warning.span),
        }
    }
}

fn resolve_reported_name(session: &Session, body: &Body, local: Local) -> Option<Ident> {
    let name = body.local_decls[local.index()].name?;
    (!session.resolve(name.text).starts_with('_')).then_some(name)
}

fn check_terminator(
    session: &Session,
    live: &LiveLocals,
    tracked: &[bool],
    body: &Body,
    terminator: &Terminator,
    warnings: &mut Vec<NeverReadWarning>,
) {
    let TerminatorKind::Call {
        destination,
        target: Some(_),
        ..
    } = &terminator.kind
    else {
        return;
    };
    if tracked[destination.local.index()]
        && !live.contains(&destination.local)
        && let Some(name) = resolve_reported_name(session, body, destination.local)
    {
        warnings.push(NeverReadWarning {
            span: terminator.span,
            name,
            kind: NeverReadKind::Value,
        });
    }
}

fn check_statement(
    session: &Session,
    live: &LiveLocals,
    tracked: &[bool],
    body: &Body,
    stmt: &Statement,
    warnings: &mut Vec<NeverReadWarning>,
) {
    let StatementKind::Assign(place, _) = &stmt.kind else {
        return;
    };
    if tracked[place.local.index()]
        && !live.contains(&place.local)
        && let Some(name) = resolve_reported_name(session, body, place.local)
    {
        warnings.push(NeverReadWarning {
            span: stmt.span,
            name,
            kind: NeverReadKind::Value,
        });
    }
}

fn apply_statement(live: &mut LiveLocals, stmt: &Statement) {
    match &stmt.kind {
        StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
            live.remove(local);
        }
        StatementKind::Assign(place, rvalue) => {
            live.remove(&place.local);
            mark_rvalue_reads(live, rvalue);
        }
        StatementKind::PlaceMention(place) => {
            mark_place_read(live, place);
        }
        StatementKind::SetDiscriminant { .. } | StatementKind::WithLend(_) => {}
    }
}

fn mark_place_read(live: &mut LiveLocals, place: &Place) {
    live.insert(place.local);
}

fn mark_operand_read(live: &mut LiveLocals, operand: &Operand) {
    match operand {
        Operand::Copy(place) | Operand::Move(place) => mark_place_read(live, place),
        Operand::Constant(_) => {}
    }
}

fn mark_rvalue_reads(live: &mut LiveLocals, rvalue: &Rvalue) {
    match rvalue {
        Rvalue::Use(operand)
        | Rvalue::UnaryOp(_, operand)
        | Rvalue::Cast { operand, .. }
        | Rvalue::New(operand)
        | Rvalue::Unsize { operand, .. } => {
            mark_operand_read(live, operand);
        }
        Rvalue::BinaryOp(_, lhs, rhs)
        | Rvalue::CheckedBinaryOp(_, lhs, rhs)
        | Rvalue::NewArray {
            elem: lhs,
            count: rhs,
        } => {
            mark_operand_read(live, lhs);
            mark_operand_read(live, rhs);
        }
        Rvalue::Aggregate(_, operands) => {
            for operand in operands {
                mark_operand_read(live, operand);
            }
        }
        Rvalue::Replace { place, value } => {
            mark_place_read(live, place);
            mark_operand_read(live, value);
        }
        Rvalue::Swap { left, right } => {
            mark_place_read(live, left);
            mark_place_read(live, right);
        }
        Rvalue::LibcCall { args, .. } => {
            for arg in args {
                mark_operand_read(live, arg);
            }
        }
        Rvalue::EncodeUtf8 { value, buffer } => {
            mark_operand_read(live, value);
            mark_operand_read(live, buffer);
        }
        Rvalue::StrEq { left, right } => {
            mark_operand_read(live, left);
            mark_operand_read(live, right);
        }
        Rvalue::SizeOf(_) | Rvalue::AlignOf(_) => {}
        Rvalue::WriteUninit { place, value } => {
            mark_place_read(live, place);
            mark_operand_read(live, value);
        }
        Rvalue::ReadUninit(place) | Rvalue::AssumeInitRef(place) | Rvalue::AssumeInitMut(place) => {
            mark_place_read(live, place)
        }
        Rvalue::Ref { place, .. } | Rvalue::Discriminant(place) | Rvalue::Len(place) => {
            mark_place_read(live, place);
        }
    }
}

fn mark_terminator_reads(live: &mut LiveLocals, terminator: &Terminator) {
    match &terminator.kind {
        TerminatorKind::SwitchInt { discr, .. } => mark_operand_read(live, discr),
        TerminatorKind::Assert { cond, msg, .. } => {
            mark_operand_read(live, cond);
            if let Some(msg) = msg.user_message() {
                mark_operand_read(live, msg);
            }
        }
        TerminatorKind::Call {
            func,
            args,
            destination,
            ..
        } => {
            live.remove(&destination.local);
            mark_operand_read(live, func);
            for arg in args {
                mark_operand_read(live, arg);
            }
        }
        TerminatorKind::Drop { place, .. } | TerminatorKind::DropIso { place, .. } => {
            mark_place_read(live, place);
        }
        TerminatorKind::Goto { .. } | TerminatorKind::Return | TerminatorKind::Unreachable => {}
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::{mir_never_read_accepts as accepts, mir_never_read_rejects as rejects};

    #[test]
    fn a_local_that_is_read_after_being_assigned_is_fine() {
        accepts("fun f() { let a = 1; let _ = a; }");
    }

    #[test]
    fn a_local_assigned_and_never_read_before_it_goes_out_of_scope_is_rejected() {
        rejects(
            "fun f() { let a = 1; }",
            "value assigned to `a` is never read",
        );
    }

    #[test]
    fn a_local_read_by_a_binary_op_is_fine() {
        accepts("fun f() { let a = 1; let b = 2; let _ = a + b; }");
    }

    #[test]
    fn reassigning_a_local_before_it_is_read_is_still_rejected() {
        rejects(
            "fun f() { let mut a = 1; a = 2; let _ = a; }",
            "value assigned to `a` is never read",
        );
    }

    #[test]
    fn a_local_read_on_only_one_branch_of_an_if_is_fine() {
        accepts("fun f(cond: bool) { let a = 1; if cond { let _ = a; } }");
    }

    #[test]
    fn a_local_read_on_every_branch_of_an_if_else_is_fine() {
        accepts(
            "fun f(cond: bool) {
                 let a = 1;
                 if cond { let _ = a; } else { let _ = a; }
             }",
        );
    }

    #[test]
    fn a_local_read_through_a_reference_is_fine() {
        accepts("fun f() { let a = 1; let _ = &a; }");
    }

    #[test]
    fn moving_a_local_into_a_call_counts_as_reading_it() {
        rejects(
            "fun take(_x: i32) {}
             fun f() { let a = 1; take(a); let b = 2; }",
            "value assigned to `b` is never read",
        );
    }

    #[test]
    fn a_local_whose_name_starts_with_underscore_is_never_reported() {
        accepts("fun f() { let _unused = 1; }");
    }

    #[test]
    fn reading_one_field_of_a_struct_local_counts_as_reading_the_whole_local() {
        accepts(
            "struct P { x: i32, y: i32 }
             fun f() {
                 let p = P { x: 1, y: 2 };
                 let _ = p.x;
             }",
        );
    }

    #[test]
    fn a_parameter_read_nowhere_in_the_body_is_rejected() {
        rejects("fun f(x: i32) {}", "parameter `x` is never read");
    }

    #[test]
    fn a_parameter_that_is_read_is_fine() {
        accepts("fun f(x: i32) { let _ = x; }");
    }

    #[test]
    fn a_parameter_read_by_a_binary_op_is_fine() {
        accepts("fun f(x: i32) { let _ = x + 1; }");
    }

    #[test]
    fn a_parameter_read_on_only_one_branch_is_fine() {
        accepts("fun f(x: i32, cond: bool) { if cond { let _ = x; } }");
    }

    #[test]
    fn a_parameter_whose_name_starts_with_underscore_is_never_reported() {
        accepts("fun f(_x: i32) {}");
    }

    #[test]
    fn an_unused_self_parameter_is_never_reported() {
        accepts(
            "struct P { v: i32 }
             impl P { fun get(&self) -> i32 { return 1; } }",
        );
    }

    #[test]
    fn only_the_unused_parameter_of_several_is_reported() {
        rejects(
            "fun f(a: i32, b: i32) { let _ = a; }",
            "parameter `b` is never read",
        );
    }
}
