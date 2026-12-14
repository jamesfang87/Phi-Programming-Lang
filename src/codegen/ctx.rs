use std::collections::HashMap;

use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::module::Module;
use inkwell::types::BasicTypeEnum;
use inkwell::values::{FunctionValue, PointerValue};

use crate::ast::Symbol;
use crate::codegen::libc::{self, Libc};
use crate::hir::Hir;
use crate::mir::Instance;
use crate::mir::vtables::VtableKey;
use crate::session::Session;
use crate::typeck::ty::Ty;
use crate::typeck::ty::ctx::TyCtx;

use super::mangle::mangle;

pub struct CodegenCtx<'ctx> {
    pub session: &'ctx Session,

    pub hir: &'ctx Hir,
    pub llvm: &'ctx Context,
    pub module: Module<'ctx>,
    pub builder: Builder<'ctx>,
    pub functions: HashMap<String, FunctionValue<'ctx>>,
    pub(super) types: HashMap<Ty, BasicTypeEnum<'ctx>>,
    pub(super) strings: HashMap<Symbol, PointerValue<'ctx>>,
    pub libc: Libc<'ctx>,
    pub(super) vtables: HashMap<VtableKey, PointerValue<'ctx>>,
    pub(super) drop_glues: HashMap<Ty, FunctionValue<'ctx>>,
    pub(super) structural_drop_glues: HashMap<Ty, FunctionValue<'ctx>>,
    pub(super) fun_thunks: HashMap<String, FunctionValue<'ctx>>,
}

impl<'ctx> CodegenCtx<'ctx> {
    pub fn new(
        session: &'ctx Session,
        hir: &'ctx Hir,
        llvm: &'ctx Context,
        module_name: &str,
    ) -> Self {
        let module = llvm.create_module(module_name);
        let libc = libc::declare_libc(llvm, &module);
        CodegenCtx {
            session,
            hir,
            llvm,
            module,
            builder: llvm.create_builder(),
            functions: HashMap::new(),
            types: HashMap::new(),
            strings: HashMap::new(),
            libc,
            vtables: HashMap::new(),
            drop_glues: HashMap::new(),
            structural_drop_glues: HashMap::new(),
            fun_thunks: HashMap::new(),
        }
    }

    pub fn mangle(&self, tcx: &TyCtx, instance: &Instance) -> String {
        mangle(self.hir, self.session, tcx, instance)
    }
}
