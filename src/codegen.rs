mod body;
mod closure;
mod ctx;
mod drop;
pub mod emit;
mod konst;
mod layout;
mod libc;
pub(crate) mod mangle;
mod place;
mod ty;
mod vtable;

use std::collections::HashMap;

use inkwell::context::Context;
use inkwell::module::Module;
use inkwell::types::BasicMetadataTypeEnum;
use inkwell::values::{BasicMetadataValueEnum, FunctionValue, IntValue, PointerValue};

use crate::hir::Hir;
use crate::mir::{Body, Instance, Mir};
use crate::session::Session;
use crate::typeck::ty::ctx::TyCtx;
use ctx::CodegenCtx;

#[derive(Debug)]
pub enum CodegenError {
    Verification(#[allow(dead_code)] String),
    Link(#[allow(dead_code)] String),
}

pub fn codegen<'ctx>(
    session: &'ctx Session,
    llvm: &'ctx Context,
    hir: &'ctx Hir,
    tcx: &mut TyCtx,
    mir: &Mir,
    instances: &HashMap<Instance, Body>,
    module_name: &str,
) -> Result<Module<'ctx>, CodegenError> {
    let mut cx = CodegenCtx::new(session, hir, llvm, module_name);

    for (instance, body) in instances {
        let name = cx.mangle(tcx, instance);
        let fn_type = ty::function_type(&mut cx, tcx, mir, body);
        let function = cx.module.add_function(&name, fn_type, None);
        cx.functions.insert(name, function);
    }

    for (instance, body) in instances {
        let name = cx.mangle(tcx, instance);
        let function = cx.functions[&name];
        body::lower_body(&mut cx, mir, tcx, body, function);
    }

    emit_c_main_trampoline(&mut cx, tcx, instances);

    Ok(cx.module)
}

fn emit_c_main_trampoline(cx: &mut CodegenCtx, tcx: &TyCtx, instances: &HashMap<Instance, Body>) {
    let phi_main = find_crate_root_main(cx, tcx, instances);

    let llvm = cx.llvm;
    let ptr_ty = llvm.ptr_type(Default::default());
    let c_main_type = llvm
        .i32_type()
        .fn_type(&[llvm.i32_type().into(), ptr_ty.into()], false);
    let c_main = cx.module.add_function("main", c_main_type, None);
    let entry = llvm.append_basic_block(c_main, "entry");
    cx.builder.position_at_end(entry);

    let args = match phi_main {
        Some((body, _)) if body.param_count == 1 => {
            let argc = c_main
                .get_nth_param(0)
                .expect("C main has an argc parameter")
                .into_int_value();
            let argv = c_main
                .get_nth_param(1)
                .expect("C main has an argv parameter")
                .into_pointer_value();
            let slice = build_args_slice(cx, c_main, argc, argv);
            vec![
                cx.builder
                    .build_extract_value(slice, 0, "args_data")
                    .expect("argument slice has a data pointer")
                    .into(),
                cx.builder
                    .build_extract_value(slice, 1, "args_len")
                    .expect("argument slice has a length")
                    .into(),
            ]
        }
        _ => Vec::new(),
    };

    let ret_val = call_main_or_zero(cx, phi_main.map(|(_, function)| function), &args);
    cx.builder.build_return(Some(&ret_val)).unwrap();
}

fn build_args_slice<'ctx>(
    cx: &mut CodegenCtx<'ctx>,
    c_main: FunctionValue<'ctx>,
    argc: IntValue<'ctx>,
    argv: PointerValue<'ctx>,
) -> inkwell::values::StructValue<'ctx> {
    let llvm = cx.llvm;
    let builder = &cx.builder;
    let ptr_ty = llvm.ptr_type(Default::default());
    let i64_ty = llvm.i64_type();
    let str_ty = llvm.struct_type(&[ptr_ty.into(), i64_ty.into()], false);
    let argc = builder
        .build_int_z_extend(argc, i64_ty, "argc")
        .expect("integer extension succeeds");

    let data = builder
        .build_array_alloca(str_ty, argc, "args_data")
        .expect("array allocation succeeds");
    let index = builder
        .build_alloca(i64_ty, "args_index")
        .expect("index allocation succeeds");
    builder
        .build_store(index, i64_ty.const_zero())
        .expect("index initialization succeeds");

    let loop_block = llvm.append_basic_block(c_main, "args_loop");
    let body_block = llvm.append_basic_block(c_main, "args_body");
    let done_block = llvm.append_basic_block(c_main, "args_done");
    builder
        .build_unconditional_branch(loop_block)
        .expect("branch to the argument loop succeeds");

    builder.position_at_end(loop_block);
    let current = builder
        .build_load(i64_ty, index, "args_index_value")
        .expect("index load succeeds")
        .into_int_value();
    let finished = builder
        .build_int_compare(inkwell::IntPredicate::UGE, current, argc, "args_finished")
        .expect("index comparison succeeds");
    builder
        .build_conditional_branch(finished, done_block, body_block)
        .expect("argument loop branch succeeds");

    builder.position_at_end(body_block);
    let argv_slot = unsafe {
        builder
            .build_gep(ptr_ty, argv, &[current], "argv_slot")
            .expect("argv element address succeeds")
    };
    let argument = builder
        .build_load(ptr_ty, argv_slot, "argv_value")
        .expect("argv load succeeds")
        .into_pointer_value();
    let strlen = cx.module.get_function("strlen").unwrap_or_else(|| {
        cx.module.add_function(
            "strlen",
            i64_ty.fn_type(&[BasicMetadataTypeEnum::from(ptr_ty)], false),
            None,
        )
    });
    let length = builder
        .build_call(strlen, &[argument.into()], "arg_length")
        .expect("strlen call succeeds")
        .try_as_basic_value()
        .basic()
        .expect("strlen returns a value")
        .into_int_value();
    let destination = unsafe {
        builder
            .build_gep(str_ty, data, &[current], "args_destination")
            .expect("argument destination address succeeds")
    };
    let pointer_field = builder
        .build_struct_gep(str_ty, destination, 0, "arg_pointer")
        .expect("argument pointer field succeeds");
    let length_field = builder
        .build_struct_gep(str_ty, destination, 1, "arg_length_field")
        .expect("argument length field succeeds");
    builder
        .build_store(pointer_field, argument)
        .expect("argument pointer store succeeds");
    builder
        .build_store(length_field, length)
        .expect("argument length store succeeds");
    let next = builder
        .build_int_add(current, i64_ty.const_int(1, false), "args_next")
        .expect("index increment succeeds");
    builder
        .build_store(index, next)
        .expect("index store succeeds");
    builder
        .build_unconditional_branch(loop_block)
        .expect("branch back to the argument loop succeeds");

    builder.position_at_end(done_block);
    let slice_ty = llvm.struct_type(&[ptr_ty.into(), i64_ty.into()], false);
    let with_pointer = builder
        .build_insert_value(slice_ty.const_zero(), data, 0, "slice_pointer")
        .expect("slice pointer insertion succeeds")
        .into_struct_value();
    builder
        .build_insert_value(with_pointer, argc, 1, "slice_length")
        .expect("slice length insertion succeeds")
        .into_struct_value()
}

fn find_crate_root_main<'ctx, 'a>(
    cx: &mut CodegenCtx<'ctx>,
    tcx: &TyCtx,
    instances: &'a HashMap<Instance, Body>,
) -> Option<(&'a Body, FunctionValue<'ctx>)> {
    let main = match crate::checks::crate_root_main_candidates(cx.session, cx.hir).as_slice() {
        [one] => *one,
        _ => return None,
    };
    let instance = instances
        .keys()
        .find(|instance| instance.def == main)
        .unwrap_or_else(|| {
            panic!(
                "codegen: `main` is declared but `mir::monomorphize` collected no instance \
                 for it, though the entry point is seeded as a root unconditionally"
            )
        });
    Some((
        &instances[instance],
        cx.functions[&cx.mangle(tcx, instance)],
    ))
}

fn call_main_or_zero<'ctx>(
    cx: &CodegenCtx<'ctx>,
    phi_main: Option<FunctionValue<'ctx>>,
    args: &[BasicMetadataValueEnum<'ctx>],
) -> IntValue<'ctx> {
    let llvm = cx.llvm;
    let zero = llvm.i32_type().const_int(0, false);
    let Some(phi_main) = phi_main else {
        return zero;
    };
    let call = cx
        .builder
        .build_call(phi_main, args, "call_phi_main")
        .unwrap();
    call.try_as_basic_value()
        .basic()
        .filter(|v| v.is_int_value() && v.into_int_value().get_type() == llvm.i32_type())
        .map(|v| v.into_int_value())
        .unwrap_or(zero)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hir::OwnerNode;

    #[test]
    fn declares_every_instance_before_lowering_any_body() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f() {}\nfun g() { f(); }");
        let llvm = inkwell::context::Context::create();
        let module = codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "test",
        )
        .expect("codegen succeeds");
        assert_eq!(module.get_functions().count(), instances.len() + 10);
    }

    fn tempdir_for_test(name: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "phi-codegen-test-{}-{name}-{}-{n}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn find_crate_root_main_picks_the_root_not_a_nested_module() {
        let (hir, _tcx, _types, _mir, _instances) = crate::testing::lower_mir_src_files(&[
            "module app;\n\nfun main() {\n}\n",
            "module app::inner;\n\nfun main() {\n}\n",
        ]);
        let found = crate::checks::check_entry_point(crate::testing::session(), &hir)
            .expect("a root-level `main` exists");
        let is_in_app_module = hir.root().items.iter().any(
            |&child| matches!(hir.def(child), OwnerNode::Module(m) if m.items.contains(&found)),
        );
        assert!(
            is_in_app_module,
            "expected the crate-root `app` module's `main`, not the nested `app::inner` one"
        );
    }

    #[test]
    fn c_main_trampoline_calls_the_crate_root_main_not_a_nested_one() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_mir_src_files(&[
            "module app;\n\nfun main() { panic(\"the crate-root main ran\"); }\n",
            "module app::inner;\n\nfun main() { panic(\"the nested main ran\"); }\n",
        ]);
        let llvm = inkwell::context::Context::create();
        let module = codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .expect("codegen succeeds");

        let dir = tempdir_for_test("root-main");
        let exe = emit::emit(
            &module,
            &emit::EmitOptions {
                output_path: dir.join("t"),
                release: false,
            },
        )
        .expect("emit succeeds");

        let output = std::process::Command::new(&exe)
            .output()
            .expect("linked binary runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("the crate-root main ran"),
            "expected the crate-root `main` to be called; stderr: {stderr:?}"
        );
        assert!(
            !stderr.contains("the nested main ran"),
            "the nested module's `main` should not have been called; stderr: {stderr:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn call_main_or_zero_returns_an_integer_result_and_zero_for_void() {
        let llvm = inkwell::context::Context::create();
        let (hir, _tcx, _types, _mir, _instances) = crate::testing::lower_to_mir("fun f() {}");
        let cx = CodegenCtx::new(crate::testing::session(), &hir, &llvm, "t");

        let int_main_type = llvm.i32_type().fn_type(&[], false);
        let int_main = cx.module.add_function("phi_main_int", int_main_type, None);
        let entry = llvm.append_basic_block(int_main, "entry");
        cx.builder.position_at_end(entry);
        let seven = llvm.i32_type().const_int(7, false);
        cx.builder.build_return(Some(&seven)).unwrap();

        let value = call_main_or_zero(&cx, Some(int_main), &[]);
        assert_eq!(value.get_type(), llvm.i32_type());

        let void_main_type = llvm.void_type().fn_type(&[], false);
        let void_main = cx
            .module
            .add_function("phi_main_void", void_main_type, None);
        let value = call_main_or_zero(&cx, Some(void_main), &[]);
        assert_eq!(value.get_type(), llvm.i32_type());

        let value = call_main_or_zero(&cx, None, &[]);
        assert_eq!(value.get_type(), llvm.i32_type());
    }
}
