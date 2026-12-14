use crate::diagnostics::checks::entry_point::{
    report_ambiguous_main, report_main_is_generic, report_main_returns_a_value,
    report_main_takes_parameters, report_missing_main,
};
use crate::hir::{DefId, Hir, OwnerNode, Res, TyKind, Type};
use crate::nameres::PrimTy;
use crate::session::Session;

pub fn check(session: &Session, hir: &Hir) -> Option<DefId> {
    let candidates = crate_root_main_candidates(session, hir);
    match candidates.as_slice() {
        [] => {
            report_missing_main(session);
            None
        }
        [one] => {
            check_signature(session, hir, *one);
            Some(*one)
        }
        _ => {
            report_ambiguous_main(session, hir, &candidates);
            None
        }
    }
}

fn check_signature(session: &Session, hir: &Hir, def_id: DefId) {
    let function = hir.function(def_id);
    let has_valid_params = match (&function.self_param, function.params.as_slice()) {
        (None, []) => true,
        (None, [args]) => is_args_slice(hir, *args),
        _ => false,
    };
    if !has_valid_params {
        let param_count = function.params.len() + usize::from(function.self_param.is_some());
        report_main_takes_parameters(session, function.span, param_count);
    }
    if let Some(ret) = function.ret {
        report_main_returns_a_value(session, hir.ty(ret).span);
    }
    if !function.generics.is_empty() {
        report_main_is_generic(session, function.span);
    }
}

fn is_args_slice(hir: &Hir, param: crate::hir::HirId) -> bool {
    let ty = hir.param(param).ty;
    let TyKind::Ref {
        base,
        mutability: crate::ast::Mutability::Immutable,
    } = &hir.ty(ty).kind
    else {
        return false;
    };
    let TyKind::Array { elem, len: None } = &hir.ty(*base).kind else {
        return false;
    };
    matches!(
        &hir.ty(*elem).kind,
        TyKind::Path { path, args }
            if args.is_empty() && path.res == Res::Type(Type::Prim(PrimTy::Str))
    )
}

pub(crate) fn crate_root_main_candidates(session: &Session, hir: &Hir) -> Vec<DefId> {
    let root = hir.root();
    let mut candidates: Vec<DefId> = root
        .items
        .iter()
        .copied()
        .filter(|&def| is_named_main(session, hir, def))
        .collect();

    for &item in &root.items {
        if let OwnerNode::Module(child) = hir.def(item) {
            candidates.extend(
                child
                    .items
                    .iter()
                    .copied()
                    .filter(|&def| is_named_main(session, hir, def)),
            );
        }
    }

    candidates
}

fn is_named_main(session: &Session, hir: &Hir, def: DefId) -> bool {
    matches!(
        hir.def(def),
        OwnerNode::Function(f) if session.resolve(f.name.text).as_ref() == "main"
    )
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::diagnostics::Severity;
    use crate::testing;

    fn diagnose(sources: &[&str], needle: &str) -> Severity {
        let hir = testing::lower_to_hir_files(sources);
        crate::testing::clear_diagnostics();
        check(crate::testing::session(), &hir);
        let reported = crate::testing::diagnostics();
        assert_eq!(reported.len(), 1, "for {sources:?}: {reported:?}");
        assert!(
            reported[0].message.contains(needle),
            "expected a diagnostic mentioning {needle:?} for {sources:?}, got {reported:?}"
        );
        reported[0].severity
    }

    fn rejects(sources: &[&str], needle: &str) {
        assert_eq!(
            diagnose(sources, needle),
            Severity::Error,
            "expected {needle:?} to be an error for {sources:?}"
        );
    }

    #[test]
    fn a_missing_main_is_only_a_warning() {
        assert_eq!(
            diagnose(&["fun f() {}\n"], "no `main` function found"),
            Severity::Warning
        );
    }

    #[test]
    fn a_main_with_parameters_is_an_error() {
        rejects(
            &["fun main(argc: i32) { let x = argc; }"],
            "the `main` function takes no parameters or one `&[str]` parameter",
        );
    }

    #[test]
    fn a_main_with_a_return_type_is_an_error() {
        rejects(
            &["fun main() -> i32 { return 1; }"],
            "the `main` function cannot return a value",
        );
    }

    #[test]
    fn main_may_take_an_args_slice() {
        let hir = testing::lower_to_hir("fun main(args: &[str]) { let count = args.len(); }");
        crate::testing::clear_diagnostics();
        let main = check(crate::testing::session(), &hir);
        assert!(crate::testing::messages().is_empty());
        assert!(main.is_some());
    }

    #[test]
    fn a_generic_main_is_an_error() {
        rejects(
            &["fun main<T>() { }"],
            "the `main` function cannot be generic",
        );
    }

    #[test]
    fn two_crate_root_mains_are_an_error() {
        rejects(
            &[
                "module app;\n\nfun main() {\n}\n",
                "module other;\n\nfun main() {\n}\n",
            ],
            "found 2 `main` functions",
        );
    }

    #[test]
    fn a_root_main_with_a_nested_module_main_is_fine() {
        let (hir, _tcx, _types, _mir, _instances) = testing::lower_mir_src_files(&[
            "module app;\n\nfun main() {\n}\n",
            "module app::inner;\n\nfun main() {\n}\n",
        ]);
        crate::testing::clear_diagnostics();
        let main = check(crate::testing::session(), &hir);
        assert!(crate::testing::messages().is_empty());
        assert!(main.is_some());
    }

    #[test]
    fn a_parameterless_main_is_fine() {
        let (hir, _tcx, _types, _mir, _instances) =
            testing::lower_to_mir("fun main() { let x = 1; }");
        crate::testing::clear_diagnostics();
        let main = check(crate::testing::session(), &hir);
        assert!(crate::testing::messages().is_empty());
        assert!(main.is_some());
    }
}
