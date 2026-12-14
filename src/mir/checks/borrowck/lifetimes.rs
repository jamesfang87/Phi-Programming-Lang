use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::ast::Mutability;
use crate::driver::source::SrcSpan;
use crate::hir::DefId;
use crate::mir::checks::borrowck::{Register, SubRegister, to_register};
use crate::mir::checks::lattice;
use crate::mir::ids::StatementId;
use crate::mir::{
    AggregateKind, AnyMode, BasicBlock, BasicBlockData, Body, Local, Operand, Place, Projection,
    Rvalue, Statement, StatementKind, Terminator, TerminatorKind, lower::Mir,
};

pub type AliasId = StatementId;

#[derive(Clone, Debug)]
pub struct Alias {
    pub id: AliasId,

    pub attached: HashSet<Register>,

    pub register: Register,

    pub kind: Mutability,

    pub with_lend: bool,

    pub span: SrcSpan,
}

#[derive(Default, Debug)]
pub struct Lifetimes {
    aliases: HashMap<AliasId, Alias>,
    live_ranges: HashMap<BasicBlock, HashMap<AliasId, Range<usize>>>,
}

impl Lifetimes {
    pub fn aliases(&self) -> &HashMap<AliasId, Alias> {
        &self.aliases
    }

    pub fn live_ranges_in(&self, block: BasicBlock) -> Option<&HashMap<AliasId, Range<usize>>> {
        self.live_ranges.get(&block)
    }
}

pub type LifetimesMap = HashMap<(DefId, Option<AnyMode>), Lifetimes>;

type HeldAliases = HashMap<Register, AliasId>;
type HeldAliasesLattice = lattice::Lattice<BasicBlock, HeldAliases>;

type LiveAliasSet = HashSet<AliasId>;
type LiveAliasLattice = lattice::Lattice<BasicBlock, LiveAliasSet>;

pub fn compute_lifetimes_map(mir: &Mir) -> LifetimesMap {
    mir.bodies
        .iter()
        .map(|(&key, body)| (key, compute_lifetimes(body)))
        .collect()
}

pub fn compute_lifetimes(body: &Body) -> Lifetimes {
    let mut aliases = collect_alias_births(body);
    let held_aliases = compute_held_aliases(body);
    record_attached_locals(body, &held_aliases, &mut aliases);
    let live_aliases = compute_live_aliases(body, &held_aliases, &aliases);
    let live_ranges = compute_live_ranges(body, &held_aliases, &live_aliases, &aliases);
    Lifetimes {
        aliases,
        live_ranges,
    }
}

fn place_needs_deref(place: &Place) -> bool {
    place
        .projections
        .iter()
        .any(|projection| matches!(projection, Projection::Deref))
}

fn creates_alias(stmt: &Statement) -> bool {
    matches!(&stmt.kind, StatementKind::Assign(_, Rvalue::Ref { .. }))
}

fn remove_local_from_held_aliases(held: &mut HeldAliases, local: Local) {
    held.retain(|register, _| register.owner != local);
}

fn remove_register_from_held_aliases(held: &mut HeldAliases, register: &Register) {
    if register.subregister.is_empty() {
        remove_local_from_held_aliases(held, register.owner);
    } else {
        held.remove(register);
    }
}

fn collect_alias_births(body: &Body) -> HashMap<AliasId, Alias> {
    let mut aliases = HashMap::new();
    for block in &body.basic_blocks {
        let mut pending_with_lend = HashSet::new();
        for stmt in &block.statements {
            if let StatementKind::WithLend(local) = stmt.kind {
                pending_with_lend.insert(local);
                continue;
            }

            if let StatementKind::Assign(
                place,
                Rvalue::Ref {
                    mutability,
                    place: borrowed,
                },
            ) = &stmt.kind
            {
                aliases.insert(
                    stmt.id,
                    Alias {
                        id: stmt.id,
                        attached: HashSet::new(),
                        register: to_register(borrowed),
                        kind: *mutability,
                        with_lend: pending_with_lend.remove(&place.local),
                        span: stmt.span,
                    },
                );
            }
        }
    }
    aliases
}

fn compute_held_aliases(body: &Body) -> HeldAliasesLattice {
    lattice::solve(
        body,
        HeldAliases::default(),
        HeldAliases::default(),
        |_current, predecessor_states| meet_held_aliases(predecessor_states),
        |entry, _id, block| {
            let mut state = entry.clone();
            for stmt in &block.statements {
                apply_statement_to_held_aliases(&mut state, stmt);
            }
            apply_terminator_to_held_aliases(&mut state, &block.terminator);
            state
        },
    )
}

fn meet_held_aliases(predecessor_states: &[&HeldAliases]) -> HeldAliases {
    let mut iter = predecessor_states.iter();
    let Some(first) = iter.next() else {
        return HeldAliases::new();
    };
    let mut agreed = (*first).clone();
    for state in iter {
        agreed.retain(|local, alias| state.get(local) == Some(alias));
    }
    agreed
}

fn apply_statement_to_held_aliases(held: &mut HeldAliases, stmt: &Statement) {
    match &stmt.kind {
        StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
            remove_local_from_held_aliases(held, *local);
        }
        StatementKind::Assign(place, rvalue) => {
            apply_assign_to_held_aliases(held, place, rvalue, stmt.id);
        }
        StatementKind::PlaceMention(_)
        | StatementKind::SetDiscriminant { .. }
        | StatementKind::WithLend(_) => {}
    }
}

fn apply_assign_to_held_aliases(
    held: &mut HeldAliases,
    place: &Place,
    rvalue: &Rvalue,
    id: AliasId,
) {
    let place_register = to_register(place);
    match rvalue {
        Rvalue::Ref { .. } => {
            held.insert(place_register, id);
        }
        Rvalue::Use(Operand::Copy(src)) => match held.get(&to_register(src)).copied() {
            Some(alias) => {
                held.insert(place_register, alias);
            }
            None => remove_register_from_held_aliases(held, &place_register),
        },
        Rvalue::Use(Operand::Move(src)) => match held.remove(&to_register(src)) {
            Some(alias) => {
                held.insert(place_register, alias);
            }
            None => remove_register_from_held_aliases(held, &place_register),
        },
        Rvalue::Aggregate(kind, operands) => {
            remove_subtree_from_held_aliases(held, &place_register);
            for (index, operand) in operands.iter().enumerate() {
                let Some(alias) = take_operand_alias(held, operand) else {
                    continue;
                };
                let projection = match kind.as_ref() {
                    AggregateKind::Array => SubRegister::ConstantIndex(index as u32),
                    _ => SubRegister::Field(index as u32),
                };
                let mut field = place_register.clone();
                field.subregister.push(projection);
                held.insert(field, alias);
            }
        }
        _ => remove_register_from_held_aliases(held, &place_register),
    }
}

fn remove_subtree_from_held_aliases(held: &mut HeldAliases, register: &Register) {
    held.retain(|held_register, _| {
        held_register.owner != register.owner
            || !held_register.subregister.starts_with(&register.subregister)
    });
}

fn take_operand_alias(held: &mut HeldAliases, operand: &Operand) -> Option<AliasId> {
    let (Operand::Copy(place) | Operand::Move(place)) = operand else {
        return None;
    };
    let register = to_register(place);
    let alias = held.get(&register).copied();
    if matches!(operand, Operand::Move(_)) {
        held.remove(&register);
    }
    alias
}

fn apply_terminator_to_held_aliases(held: &mut HeldAliases, terminator: &Terminator) {
    match &terminator.kind {
        TerminatorKind::Call { destination, .. } => {
            remove_register_from_held_aliases(held, &to_register(destination));
        }
        TerminatorKind::Drop { place, .. } | TerminatorKind::DropIso { place, .. } => {
            remove_register_from_held_aliases(held, &to_register(place));
        }
        TerminatorKind::Goto { .. }
        | TerminatorKind::SwitchInt { .. }
        | TerminatorKind::Assert { .. }
        | TerminatorKind::Return
        | TerminatorKind::Unreachable => {}
    }
}

fn record_attached_locals(
    body: &Body,
    held_aliases: &HeldAliasesLattice,
    aliases: &mut HashMap<AliasId, Alias>,
) {
    for (index, block) in body.basic_blocks.iter().enumerate() {
        let id = BasicBlock::from_usize(index);
        let entry = held_aliases
            .entry(id)
            .expect("every block's entry is given above");
        let mut states = held_aliases_before_each_statement(entry, block);
        states.push(
            held_aliases
                .exit(id)
                .expect("every block's exit is given above")
                .clone(),
        );

        for state in &states {
            for (register, &alias_id) in state {
                if let Some(alias) = aliases.get_mut(&alias_id) {
                    alias.attached.insert(register.clone());
                }
            }
        }
    }
}

fn held_aliases_before_each_statement(
    entry: &HeldAliases,
    block: &BasicBlockData,
) -> Vec<HeldAliases> {
    let mut states = Vec::with_capacity(block.statements.len() + 1);
    let mut current = entry.clone();
    states.push(current.clone());
    for stmt in &block.statements {
        apply_statement_to_held_aliases(&mut current, stmt);
        states.push(current.clone());
    }
    states
}

fn mark_place_alias_used(
    aliases: &HashMap<AliasId, Alias>,
    held: &HeldAliases,
    place: &Place,
    used: &mut LiveAliasSet,
) {
    let mut register = Register {
        owner: place.local,
        subregister: Vec::new(),
    };
    for &projection in &place.projections {
        match projection {
            Projection::Field(n) => register.subregister.push(SubRegister::Field(n)),
            Projection::ConstantIndex(n) => {
                register.subregister.push(SubRegister::ConstantIndex(n))
            }
            Projection::Downcast(_) | Projection::Index(_) => {}
            Projection::Deref => {
                let Some(&alias_id) = held.get(&register) else {
                    return;
                };
                used.insert(alias_id);
                register = aliases[&alias_id].register.clone();
            }
        }
    }

    if let Some(&alias_id) = held.get(&register) {
        used.insert(alias_id);
    }
}

fn mark_operand_alias_used(
    aliases: &HashMap<AliasId, Alias>,
    held: &HeldAliases,
    operand: &Operand,
    used: &mut LiveAliasSet,
) {
    match operand {
        Operand::Copy(place) | Operand::Move(place) => {
            mark_place_alias_used(aliases, held, place, used)
        }
        Operand::Constant(_) => {}
    }
}

fn mark_rvalue_aliases_used(
    aliases: &HashMap<AliasId, Alias>,
    held: &HeldAliases,
    rvalue: &Rvalue,
    used: &mut LiveAliasSet,
) {
    match rvalue {
        Rvalue::Use(operand)
        | Rvalue::UnaryOp(_, operand)
        | Rvalue::Cast { operand, .. }
        | Rvalue::New(operand)
        | Rvalue::Unsize { operand, .. } => {
            mark_operand_alias_used(aliases, held, operand, used);
        }
        Rvalue::BinaryOp(_, lhs, rhs)
        | Rvalue::CheckedBinaryOp(_, lhs, rhs)
        | Rvalue::NewArray {
            elem: lhs,
            count: rhs,
        } => {
            mark_operand_alias_used(aliases, held, lhs, used);
            mark_operand_alias_used(aliases, held, rhs, used);
        }
        Rvalue::Aggregate(_, operands) => {
            for operand in operands {
                mark_operand_alias_used(aliases, held, operand, used);
            }
        }
        Rvalue::Replace { place, value } => {
            mark_place_alias_used(aliases, held, place, used);
            mark_operand_alias_used(aliases, held, value, used);
        }
        Rvalue::Swap { left, right } => {
            mark_place_alias_used(aliases, held, left, used);
            mark_place_alias_used(aliases, held, right, used);
        }
        Rvalue::LibcCall { args, .. } => {
            for arg in args {
                mark_operand_alias_used(aliases, held, arg, used);
            }
        }
        Rvalue::EncodeUtf8 { value, buffer } => {
            mark_operand_alias_used(aliases, held, value, used);
            mark_operand_alias_used(aliases, held, buffer, used);
        }
        Rvalue::StrEq { left, right } => {
            mark_operand_alias_used(aliases, held, left, used);
            mark_operand_alias_used(aliases, held, right, used);
        }
        Rvalue::SizeOf(_) | Rvalue::AlignOf(_) => {}
        Rvalue::WriteUninit { place, value } => {
            mark_place_alias_used(aliases, held, place, used);
            mark_operand_alias_used(aliases, held, value, used);
        }
        Rvalue::ReadUninit(place) | Rvalue::AssumeInitRef(place) | Rvalue::AssumeInitMut(place) => {
            mark_place_alias_used(aliases, held, place, used);
        }
        Rvalue::Ref { place, .. } | Rvalue::Discriminant(place) | Rvalue::Len(place) => {
            mark_place_alias_used(aliases, held, place, used);
        }
    }
}

fn mark_statement_aliases_used(
    aliases: &HashMap<AliasId, Alias>,
    held: &HeldAliases,
    stmt: &Statement,
    used: &mut LiveAliasSet,
) {
    match &stmt.kind {
        StatementKind::Assign(place, rvalue) => {
            if place_needs_deref(place) {
                mark_place_alias_used(aliases, held, place, used);
            }
            mark_rvalue_aliases_used(aliases, held, rvalue, used);
        }
        StatementKind::PlaceMention(place) => {
            mark_place_alias_used(aliases, held, place, used);
        }
        StatementKind::SetDiscriminant { place, .. } => {
            mark_place_alias_used(aliases, held, place, used)
        }
        StatementKind::StorageLive(_) | StatementKind::StorageDead(_) => {}
        StatementKind::WithLend(_) => {}
    }
}

fn mark_terminator_aliases_used(
    aliases: &HashMap<AliasId, Alias>,
    held: &HeldAliases,
    terminator: &Terminator,
    used: &mut LiveAliasSet,
) {
    match &terminator.kind {
        TerminatorKind::SwitchInt { discr, .. } => {
            mark_operand_alias_used(aliases, held, discr, used)
        }
        TerminatorKind::Assert { cond, msg, .. } => {
            mark_operand_alias_used(aliases, held, cond, used);
            if let Some(msg) = msg.user_message() {
                mark_operand_alias_used(aliases, held, msg, used);
            }
        }
        TerminatorKind::Call {
            func,
            args,
            destination,
            ..
        } => {
            mark_operand_alias_used(aliases, held, func, used);
            for arg in args {
                mark_operand_alias_used(aliases, held, arg, used);
            }
            if place_needs_deref(destination) {
                mark_place_alias_used(aliases, held, destination, used);
            }
        }
        TerminatorKind::Drop { place, .. } | TerminatorKind::DropIso { place, .. } => {
            mark_place_alias_used(aliases, held, place, used)
        }
        TerminatorKind::Goto { .. } | TerminatorKind::Return | TerminatorKind::Unreachable => {}
    }
}

fn compute_live_aliases(
    body: &Body,
    held_aliases: &HeldAliasesLattice,
    aliases: &HashMap<AliasId, Alias>,
) -> LiveAliasLattice {
    lattice::solve_backward(
        body,
        LiveAliasSet::default(),
        LiveAliasSet::default(),
        |_current, successor_states| meet_live_aliases(successor_states),
        |exit, id, block| {
            let entry_held = held_aliases
                .entry(id)
                .expect("every block's entry is given above");
            let held_states = held_aliases_before_each_statement(entry_held, block);

            let mut current = exit.clone();
            mark_terminator_aliases_used(
                aliases,
                &held_states[block.statements.len()],
                &block.terminator,
                &mut current,
            );
            for (index, stmt) in block.statements.iter().enumerate().rev() {
                if creates_alias(stmt) {
                    current.remove(&stmt.id);
                }
                mark_statement_aliases_used(aliases, &held_states[index], stmt, &mut current);
            }
            current
        },
    )
}

fn meet_live_aliases(states: &[&LiveAliasSet]) -> LiveAliasSet {
    let mut merged = LiveAliasSet::new();
    for state in states {
        merged.extend((*state).iter().copied());
    }
    merged
}

fn live_aliases_before_each_statement(
    exit: &LiveAliasSet,
    held_states: &[HeldAliases],
    block: &BasicBlockData,
    aliases: &HashMap<AliasId, Alias>,
) -> Vec<LiveAliasSet> {
    let mut before_each = vec![LiveAliasSet::default(); block.statements.len() + 1];
    let mut current = exit.clone();
    mark_terminator_aliases_used(
        aliases,
        &held_states[block.statements.len()],
        &block.terminator,
        &mut current,
    );
    before_each[block.statements.len()] = current.clone();
    for (index, stmt) in block.statements.iter().enumerate().rev() {
        if creates_alias(stmt) {
            current.remove(&stmt.id);
            before_each[index + 1].insert(stmt.id);
        }
        mark_statement_aliases_used(aliases, &held_states[index], stmt, &mut current);
        before_each[index] = current.clone();
    }
    before_each
}

fn compute_live_ranges(
    body: &Body,
    held_aliases: &HeldAliasesLattice,
    live_aliases: &LiveAliasLattice,
    aliases: &HashMap<AliasId, Alias>,
) -> HashMap<BasicBlock, HashMap<AliasId, Range<usize>>> {
    let mut live_ranges: HashMap<BasicBlock, HashMap<AliasId, Range<usize>>> = HashMap::new();

    for (index, block) in body.basic_blocks.iter().enumerate() {
        let id = BasicBlock::from_usize(index);
        let entry_held = held_aliases
            .entry(id)
            .expect("every block's entry is given above");
        let held_states = held_aliases_before_each_statement(entry_held, block);
        let exit_live = live_aliases
            .exit(id)
            .expect("every block's exit is given above");
        let live_states =
            live_aliases_before_each_statement(exit_live, &held_states, block, aliases);

        for alias in aliases.values() {
            if let Some(range) = alias_live_range(alias, &held_states, &live_states) {
                live_ranges.entry(id).or_default().insert(alias.id, range);
            }
        }
    }

    live_ranges
}

fn alias_live_range(
    alias: &Alias,
    held_states: &[HeldAliases],
    live_states: &[LiveAliasSet],
) -> Option<Range<usize>> {
    let mut start = None;
    let mut end = 0;
    for (point, held_state) in held_states.iter().enumerate() {
        let alive = if alias.with_lend {
            held_state.values().any(|&holder| holder == alias.id)
        } else {
            live_states[point].contains(&alias.id)
        };
        if alive {
            start.get_or_insert(point);
            end = point + 1;
        }
    }
    start.map(|start| start..end)
}

#[cfg(test)]
mod tests {
    use crate::ast::Mutability;
    use crate::hir::Hir;
    use crate::mir::BasicBlock;
    use crate::mir::checks::borrowck::lifetimes::compute_lifetimes;
    use crate::mir::lower::Mir;
    use crate::testing::{first_function, lower_to_hir_with_ops};

    fn lower_mir_src(src: &str) -> (Hir, Mir) {
        let hir = lower_to_hir_with_ops(src);
        crate::testing::clear_diagnostics();
        let checked = crate::typeck::check(crate::testing::session(), &hir);
        let diagnostics = crate::testing::diagnostics();
        assert!(
            diagnostics.is_empty(),
            "unexpected diagnostics for {src:?}: {diagnostics:?}"
        );
        let crate::typeck::TypeckOutput {
            mut tcx,
            types,
            copies,
        } = checked;
        let program = crate::mir::lower::lower(
            crate::testing::session(),
            &hir,
            &mut tcx,
            &types,
            copies,
            crate::driver::cli::Mode::Debug,
        );
        (hir, program)
    }

    fn first_function_body<'a>(program: &'a Mir, hir: &Hir) -> &'a crate::mir::Body {
        let def_id = first_function(hir);
        program
            .bodies
            .get(&(def_id, None))
            .unwrap_or_else(|| panic!("no lowered body for the first function"))
    }

    #[test]
    fn a_borrow_used_once_right_after_its_birth_is_alive_for_exactly_those_two_statements() {
        let (hir, program) = lower_mir_src("fun f(a: i32) { let r = &a; let _ = *r; }");
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        assert_eq!(lifetimes.aliases.len(), 1);
        let alias = lifetimes.aliases.values().next().unwrap();
        assert!(!alias.with_lend);
        assert_eq!(alias.kind, Mutability::Immutable);
        let ranges = &lifetimes.live_ranges[&BasicBlock::from_usize(0)];
        let range = ranges.get(&alias.id).unwrap();
        assert_eq!(range.end - range.start, 2);
    }

    #[test]
    fn a_borrow_never_used_again_dies_right_after_its_birth_statement() {
        let (hir, program) = lower_mir_src("fun f(a: i32) { let r = &a; let _ = 1; let _ = 2; }");
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        let alias = lifetimes.aliases.values().next().unwrap();
        let range = lifetimes.live_ranges[&BasicBlock::from_usize(0)]
            .get(&alias.id)
            .unwrap();
        assert_eq!(range.end - range.start, 1);
    }

    #[test]
    fn a_with_lend_alias_stays_alive_through_the_end_of_the_with_block_with_no_more_uses() {
        let (hir, program) = lower_mir_src(
            "fun f(a: i32) {
                 with r = &a {
                     let _ = *r;
                     let _ = 1;
                     let _ = 2;
                 }
             }",
        );
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        let alias = lifetimes
            .aliases
            .values()
            .find(|alias| alias.with_lend)
            .expect("the with lend produced a with-scoped alias");
        let range = lifetimes.live_ranges[&BasicBlock::from_usize(0)]
            .get(&alias.id)
            .unwrap();
        assert!(range.end - range.start > 2);
    }

    #[test]
    fn reassigning_a_with_lend_local_manually_does_not_extend_the_new_borrows_lifetime() {
        let (hir, program) = lower_mir_src(
            "fun f(a: i32, b: i32) {
                 with r = &a {
                     let _ = *r;
                     r = &b;
                     let _ = *r;
                     let _ = 1;
                     let _ = 2;
                 }
             }",
        );
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        let mut with_lend_flags: Vec<bool> = lifetimes
            .aliases
            .values()
            .map(|alias| alias.with_lend)
            .collect();
        with_lend_flags.sort();
        assert_eq!(
            with_lend_flags,
            vec![false, true],
            "only the with clause's own initializer is with-scoped, not the later reassignment"
        );
        let reassigned = lifetimes
            .aliases
            .values()
            .find(|alias| !alias.with_lend)
            .unwrap();
        let range = lifetimes.live_ranges[&BasicBlock::from_usize(0)]
            .get(&reassigned.id)
            .unwrap();
        assert_eq!(
            range.end - range.start,
            2,
            "the reassigned borrow follows NLL and dies right after its one use"
        );
    }

    #[test]
    fn a_shared_borrow_copied_into_another_local_attaches_to_both() {
        let (hir, program) = lower_mir_src(
            "fun f(a: i32) {
                 let r = &a;
                 let s = r;
                 let _ = *r;
                 let _ = *s;
             }",
        );
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        let alias = lifetimes.aliases.values().next().unwrap();
        assert_eq!(alias.attached.len(), 2);
        let name_of = |register: &crate::mir::checks::borrowck::Register| {
            body.local_decls[register.owner.index()]
                .name
                .map(|name| crate::testing::resolve(name.text).to_string())
        };
        let mut names: Vec<_> = alias.attached.iter().filter_map(name_of).collect();
        names.sort();
        assert_eq!(names, vec!["r".to_string(), "s".to_string()]);
    }

    #[test]
    fn a_mutable_borrow_moved_into_another_local_transfers_rather_than_duplicates() {
        let (hir, program) = lower_mir_src(
            "fun f(a: i32) {
                 let mut a = a;
                 let r = &mut a;
                 let s = r;
                 let _ = *s;
             }",
        );
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        let alias = lifetimes.aliases.values().next().unwrap();
        assert_eq!(alias.kind, Mutability::Mutable);
        assert_eq!(alias.attached.len(), 2);
    }

    #[test]
    fn a_borrow_of_one_struct_field_is_tracked_as_a_field_precise_alias() {
        let (hir, program) = lower_mir_src(
            "struct P { x: i32, y: i32 }
             fun f(p: P) {
                 let r = &p.x;
                 let _ = *r;
             }",
        );
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        assert_eq!(
            lifetimes.aliases.len(),
            1,
            "a field borrow is now a tracked alias, not invisible to this pass"
        );
        let alias = lifetimes.aliases.values().next().unwrap();
        assert!(
            !alias.register.subregister.is_empty(),
            "the alias remembers which field it borrows from, not just the owning local"
        );
    }

    #[test]
    fn borrows_of_disjoint_struct_fields_are_independent_aliases() {
        let (hir, program) = lower_mir_src(
            "struct P { x: i32, y: i32 }
             fun f(p: P) {
                 let rx = &p.x;
                 let ry = &p.y;
                 let _ = *rx;
                 let _ = *ry;
             }",
        );
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        assert_eq!(
            lifetimes.aliases.len(),
            2,
            "borrowing two disjoint fields of the same local produces two independent aliases"
        );
        let borrowed_registers: Vec<_> = lifetimes
            .aliases
            .values()
            .map(|alias| alias.register.subregister.clone())
            .collect();
        assert_ne!(
            borrowed_registers[0], borrowed_registers[1],
            "the two aliases are keyed to different fields, not merged onto the whole local"
        );
    }

    #[test]
    fn a_borrow_of_an_array_element_is_still_tracked_but_collapses_to_the_whole_array() {
        let (hir, program) = lower_mir_src(
            "fun f(a: [i32; 4], i: i32) {
                 let r = &a[i];
                 let _ = *r;
             }",
        );
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        assert_eq!(
            lifetimes.aliases.len(),
            1,
            "an index borrow is still tracked, unlike a Deref-involving place"
        );
        let alias = lifetimes.aliases.values().next().unwrap();
        assert!(
            alias.register.subregister.is_empty(),
            "a runtime index isn't representable as a SubRegister entry, so the borrow \
             collapses to the whole array's register rather than a slot-precise one"
        );
    }

    #[test]
    fn borrows_of_two_different_array_elements_are_not_told_apart() {
        let (hir, program) = lower_mir_src(
            "fun f(a: [i32; 4], i: i32, j: i32) {
                 let rx = &a[i];
                 let ry = &a[j];
                 let _ = *rx;
                 let _ = *ry;
             }",
        );
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        assert_eq!(
            lifetimes.aliases.len(),
            2,
            "a[i] and a[j] are still two separate borrow expressions, so two aliases"
        );
        let borrowed_registers: Vec<_> = lifetimes
            .aliases
            .values()
            .map(|alias| alias.register.clone())
            .collect();
        assert_eq!(
            borrowed_registers[0], borrowed_registers[1],
            "unlike p.x vs p.y, a[i] and a[j] collapse onto the exact same register: the \
             compiler can't prove i != j, so it can't tell these two borrows apart"
        );
    }

    #[test]
    fn a_literal_array_index_is_more_precise_than_a_variable_one() {
        let (hir, program) = lower_mir_src(
            "fun f(a: [i32; 4]) {
                 let rx = &a[0];
                 let ry = &a[1];
                 let _ = *rx;
                 let _ = *ry;
             }",
        );
        let body = first_function_body(&program, &hir);
        let lifetimes = compute_lifetimes(body);
        let borrowed_registers: Vec<_> = lifetimes
            .aliases
            .values()
            .map(|alias| alias.register.clone())
            .collect();
        assert_ne!(
            borrowed_registers[0], borrowed_registers[1],
            "a[0] and a[1] lower through Projection::ConstantIndex, which to_register carries \
             into distinct SubRegister::ConstantIndex entries -- unlike a[i], these two borrows \
             are told apart as disjoint slots of a"
        );
    }
}
