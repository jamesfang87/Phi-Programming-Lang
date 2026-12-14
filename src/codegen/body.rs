use std::collections::HashMap;

use inkwell::basic_block::BasicBlock;
use inkwell::intrinsics::Intrinsic;
use inkwell::types::{BasicMetadataTypeEnum, BasicType, BasicTypeEnum, FunctionType};
use inkwell::values::{
    BasicMetadataValueEnum, BasicValue, BasicValueEnum, FunctionValue, PointerValue,
};
use inkwell::{FloatPredicate, IntPredicate};

use super::ctx::CodegenCtx;
use super::konst::IntegerSignedness;
use super::ty::ReturnStrategy;
use super::{konst, layout, place, ty};
use crate::ast::{BinaryOp, UnaryOp};
use crate::hir::DefId;
use crate::mir::{
    AggregateKind, AssertMessage, Body, CastKind, ConstKind, Constant, FunRef, Instance,
    LibcFunction, Local, LocalDecl, Mir, Operand, Place, Projection, Rvalue, Statement,
    StatementKind, Terminator, TerminatorKind, VariantIdx,
};
use crate::nameres::PrimTy;
use crate::typeck::ty::ctx::TyCtx;
use crate::typeck::ty::{Ty, TyKind};

pub fn lower_body<'ctx>(
    cx: &mut CodegenCtx<'ctx>,
    mir: &Mir,
    tcx: &mut TyCtx,
    body: &Body,
    function: FunctionValue<'ctx>,
) {
    let entry = cx.llvm.append_basic_block(function, "entry");
    cx.builder.position_at_end(entry);

    let return_strategy = ReturnStrategy::from_abi(ty::classify_abi(tcx, body.local_decls[0].ty));
    let locals = alloca_locals(cx, mir, tcx, body, function, return_strategy);
    let mut ctx = BodyCodegenCtx {
        cx,
        mir,
        tcx,
        locals: &locals,
        local_decls: &body.local_decls,
    };
    ctx.unpack_params(body, function, return_strategy);
    let blocks = create_basic_blocks(ctx.cx, function, body);
    ctx.cx
        .builder
        .build_unconditional_branch(blocks[0])
        .unwrap();

    for (i, basic_block) in body.basic_blocks.iter().enumerate() {
        ctx.cx.builder.position_at_end(blocks[i]);
        ctx.lower_basic_block(&blocks, basic_block, return_strategy);
    }
}

fn create_basic_blocks<'ctx>(
    cx: &CodegenCtx<'ctx>,
    function: FunctionValue<'ctx>,
    body: &Body,
) -> Vec<BasicBlock<'ctx>> {
    body.basic_blocks
        .iter()
        .enumerate()
        .map(|(i, _)| cx.llvm.append_basic_block(function, &format!("bb{i}")))
        .collect()
}

fn alloca_locals<'ctx>(
    cx: &mut CodegenCtx<'ctx>,
    mir: &Mir,
    tcx: &mut TyCtx,
    body: &Body,
    function: FunctionValue<'ctx>,
    return_strategy: ReturnStrategy,
) -> HashMap<Local, PointerValue<'ctx>> {
    let mut locals = std::collections::HashMap::new();
    let skip = if return_strategy.has_return_slot() {
        locals.insert(
            Local::from_usize(0),
            function.get_nth_param(0).unwrap().into_pointer_value(),
        );
        1
    } else {
        0
    };
    for (i, decl) in body.local_decls.iter().enumerate().skip(skip) {
        let llvm_ty = ty::llvm_type(cx, tcx, mir, decl.ty);
        let alloca = cx.builder.build_alloca(llvm_ty, &format!("_{i}")).unwrap();
        locals.insert(Local::from_usize(i), alloca);
    }
    locals
}

fn operand_ty(tcx: &mut TyCtx, local_decls: &[LocalDecl], operand: &Operand) -> Ty {
    match operand {
        Operand::Constant(constant) => constant.ty,
        Operand::Copy(place_) | Operand::Move(place_) => {
            crate::mir::place_ty(tcx, local_decls, place_)
        }
    }
}

fn fat_pointer_type<'ctx>(cx: &CodegenCtx<'ctx>) -> inkwell::types::StructType<'ctx> {
    cx.llvm.struct_type(
        &[
            cx.llvm.ptr_type(Default::default()).into(),
            cx.llvm.i64_type().into(),
        ],
        false,
    )
}

/// Returns a `{ data pointer, metadata }` pair, the value an unsized reference or `iso` lowers to.
fn build_fat_pointer<'ctx>(
    cx: &CodegenCtx<'ctx>,
    data_ptr: PointerValue<'ctx>,
    metadata: inkwell::values::IntValue<'ctx>,
) -> BasicValueEnum<'ctx> {
    let fat_pointer_ty = fat_pointer_type(cx);
    let mut agg = fat_pointer_ty.get_undef();
    agg = cx
        .builder
        .build_insert_value(agg, data_ptr, 0, "fat0")
        .unwrap()
        .into_struct_value();
    agg = cx
        .builder
        .build_insert_value(agg, metadata, 1, "fat1")
        .unwrap()
        .into_struct_value();
    agg.into()
}

fn is_fat_value(tcx: &TyCtx, ty: Ty) -> bool {
    match tcx.kind(ty) {
        TyKind::Primitive(PrimTy::Str) | TyKind::Dyn { .. } | TyKind::Fun { .. } => true,
        TyKind::Ref { base, .. } | TyKind::Iso(base) => layout::is_unsized(tcx, *base),
        _ => false,
    }
}

struct LibcCall<'a, 'ctx> {
    cx: &'a mut CodegenCtx<'ctx>,
    tcx: &'a mut TyCtx,
    mir: &'a Mir,
    locals: &'a HashMap<Local, PointerValue<'ctx>>,
    local_decls: &'a [LocalDecl],
    dest_ty: Ty,
    args: &'a [Operand],
}

impl<'ctx> LibcCall<'_, 'ctx> {
    fn lower(&mut self, function: LibcFunction) -> BasicValueEnum<'ctx> {
        match function {
            LibcFunction::Malloc => self.malloc(),
            LibcFunction::Free => self.free(),
            LibcFunction::Realloc => self.realloc(),
            LibcFunction::Memcpy => self.memcpy(),
            LibcFunction::Memset => self.memset(),
            LibcFunction::Memcmp => self.memcmp(),
            LibcFunction::Read | LibcFunction::Write => self.read_or_write(function),
        }
    }

    fn operand(&mut self, index: usize) -> BasicValueEnum<'ctx> {
        lower_operand(
            self.cx,
            self.tcx,
            self.mir,
            self.locals,
            self.local_decls,
            &self.args[index],
        )
    }

    fn malloc(&mut self) -> BasicValueEnum<'ctx> {
        let elem = array_elem_of_iso(self.tcx, self.dest_ty);
        let elem_size = elem_size(self.cx, self.tcx, self.mir, elem);
        let count = self.operand(0).into_int_value();
        let total = self
            .cx
            .builder
            .build_int_mul(elem_size, count, "malloc_size")
            .unwrap();
        let call = self
            .cx
            .builder
            .build_call(self.cx.libc.malloc, &[total.into()], "malloc")
            .unwrap();
        let data = call
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        build_fat_pointer(self.cx, data, count)
    }

    fn free(&mut self) -> BasicValueEnum<'ctx> {
        let buffer = self.operand(0);
        let data = fat_pointer_data(self.cx, buffer);
        self.cx
            .builder
            .build_call(self.cx.libc.free, &[data.into()], "free")
            .unwrap();
        unit_value(self.cx)
    }

    fn realloc(&mut self) -> BasicValueEnum<'ctx> {
        let buffer_ty = operand_ty(self.tcx, self.local_decls, &self.args[0]);
        let elem = array_elem_of_iso(self.tcx, buffer_ty);
        let elem_size = elem_size(self.cx, self.tcx, self.mir, elem);
        let buffer = self.operand(0);
        let data = fat_pointer_data(self.cx, buffer);
        let count = self.operand(1).into_int_value();
        let total = self
            .cx
            .builder
            .build_int_mul(elem_size, count, "realloc_size")
            .unwrap();
        let call = self
            .cx
            .builder
            .build_call(
                self.cx.libc.realloc,
                &[data.into(), total.into()],
                "realloc",
            )
            .unwrap();
        let data = call
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        build_fat_pointer(self.cx, data, count)
    }

    fn memcpy(&mut self) -> BasicValueEnum<'ctx> {
        let dst_ty = operand_ty(self.tcx, self.local_decls, &self.args[0]);
        let elem = slice_elem(self.tcx, dst_ty);
        let elem_size = elem_size(self.cx, self.tcx, self.mir, elem);
        let dst_value = self.operand(0);
        let dst = fat_pointer_data(self.cx, dst_value);
        let src_value = self.operand(1);
        let src = fat_pointer_data(self.cx, src_value);
        let count = self.operand(2).into_int_value();
        let bytes = self
            .cx
            .builder
            .build_int_mul(elem_size, count, "memcpy_size")
            .unwrap();
        self.cx
            .builder
            .build_call(
                self.cx.libc.memcpy,
                &[dst.into(), src.into(), bytes.into()],
                "memcpy",
            )
            .unwrap();
        unit_value(self.cx)
    }

    fn memset(&mut self) -> BasicValueEnum<'ctx> {
        let dst_ty = operand_ty(self.tcx, self.local_decls, &self.args[0]);
        let elem = slice_elem(self.tcx, dst_ty);
        let elem_size = elem_size(self.cx, self.tcx, self.mir, elem);
        let dst_value = self.operand(0);
        let dst = fat_pointer_data(self.cx, dst_value);
        let value = self.operand(1).into_int_value();
        let value = self
            .cx
            .builder
            .build_int_z_extend(value, self.cx.llvm.i32_type(), "memset_value")
            .unwrap();
        let count = self.operand(2).into_int_value();
        let bytes = self
            .cx
            .builder
            .build_int_mul(elem_size, count, "memset_size")
            .unwrap();
        self.cx
            .builder
            .build_call(
                self.cx.libc.memset,
                &[dst.into(), value.into(), bytes.into()],
                "memset",
            )
            .unwrap();
        unit_value(self.cx)
    }

    fn memcmp(&mut self) -> BasicValueEnum<'ctx> {
        let left_value = self.operand(0);
        let left = fat_pointer_data(self.cx, left_value);
        let right_value = self.operand(1);
        let right = fat_pointer_data(self.cx, right_value);
        let count = self.operand(2).into_int_value();
        self.cx
            .builder
            .build_call(
                self.cx.libc.memcmp,
                &[left.into(), right.into(), count.into()],
                "memcmp",
            )
            .unwrap()
            .try_as_basic_value()
            .unwrap_basic()
    }

    fn read_or_write(&mut self, function: LibcFunction) -> BasicValueEnum<'ctx> {
        let fd = self.operand(0).into_int_value();
        let buffer_value = self.operand(1);
        let buffer = fat_pointer_data(self.cx, buffer_value);
        let count = self.operand(2).into_int_value();
        let function = if function == LibcFunction::Read {
            self.cx.libc.read
        } else {
            self.cx.libc.write
        };
        self.cx
            .builder
            .build_call(function, &[fd.into(), buffer.into(), count.into()], "io")
            .unwrap()
            .try_as_basic_value()
            .unwrap_basic()
    }
}

fn encode_utf8_bytes<'ctx>(
    cx: &CodegenCtx<'ctx>,
    code_point: inkwell::values::IntValue<'ctx>,
) -> (
    [inkwell::values::IntValue<'ctx>; 4],
    inkwell::values::IntValue<'ctx>,
) {
    let i32_ty = cx.llvm.i32_type();
    let mask_3f = i32_ty.const_int(0x3F, false);
    let mark_80 = i32_ty.const_int(0x80, false);
    let mark_c0 = i32_ty.const_int(0xC0, false);
    let mark_e0 = i32_ty.const_int(0xE0, false);
    let mark_f0 = i32_ty.const_int(0xF0, false);

    let below_80 = cx
        .builder
        .build_int_compare(
            IntPredicate::ULT,
            code_point,
            i32_ty.const_int(0x80, false),
            "utf8_1",
        )
        .unwrap();
    let below_800 = cx
        .builder
        .build_int_compare(
            IntPredicate::ULT,
            code_point,
            i32_ty.const_int(0x800, false),
            "utf8_2",
        )
        .unwrap();
    let below_10000 = cx
        .builder
        .build_int_compare(
            IntPredicate::ULT,
            code_point,
            i32_ty.const_int(0x10000, false),
            "utf8_3",
        )
        .unwrap();

    let shifted_6 = cx
        .builder
        .build_right_shift(code_point, i32_ty.const_int(6, false), false, "utf8_shr6")
        .unwrap();
    let shifted_12 = cx
        .builder
        .build_right_shift(code_point, i32_ty.const_int(12, false), false, "utf8_shr12")
        .unwrap();
    let shifted_18 = cx
        .builder
        .build_right_shift(code_point, i32_ty.const_int(18, false), false, "utf8_shr18")
        .unwrap();
    let low_6 = cx
        .builder
        .build_and(code_point, mask_3f, "utf8_low6")
        .unwrap();
    let low_12 = cx
        .builder
        .build_and(shifted_6, mask_3f, "utf8_low12")
        .unwrap();
    let low_18 = cx
        .builder
        .build_and(shifted_12, mask_3f, "utf8_low18")
        .unwrap();

    let second = cx.builder.build_or(mark_80, low_6, "utf8_second").unwrap();
    let third = cx.builder.build_or(mark_80, low_12, "utf8_third").unwrap();
    let fourth = cx.builder.build_or(mark_80, low_18, "utf8_fourth").unwrap();
    let two_lead = cx
        .builder
        .build_or(mark_c0, shifted_6, "utf8_two_lead")
        .unwrap();
    let three_lead = cx
        .builder
        .build_or(mark_e0, shifted_12, "utf8_three_lead")
        .unwrap();
    let four_lead = cx
        .builder
        .build_or(mark_f0, shifted_18, "utf8_four_lead")
        .unwrap();

    let lead_34 = cx
        .builder
        .build_select(below_10000, three_lead, four_lead, "utf8_lead34")
        .unwrap()
        .into_int_value();
    let lead_234 = cx
        .builder
        .build_select(below_800, two_lead, lead_34, "utf8_lead234")
        .unwrap()
        .into_int_value();
    let byte_0 = cx
        .builder
        .build_select(below_80, code_point, lead_234, "utf8_byte0")
        .unwrap()
        .into_int_value();

    let tail_34 = cx
        .builder
        .build_select(below_10000, third, fourth, "utf8_tail34")
        .unwrap()
        .into_int_value();
    let byte_1 = cx
        .builder
        .build_select(below_800, second, tail_34, "utf8_byte1")
        .unwrap()
        .into_int_value();
    let byte_2 = cx
        .builder
        .build_select(below_10000, second, third, "utf8_byte2")
        .unwrap()
        .into_int_value();
    let byte_3 = second;

    let count_34 = cx
        .builder
        .build_select(
            below_10000,
            i32_ty.const_int(3, false),
            i32_ty.const_int(4, false),
            "utf8_count34",
        )
        .unwrap()
        .into_int_value();
    let count_234 = cx
        .builder
        .build_select(
            below_800,
            i32_ty.const_int(2, false),
            count_34,
            "utf8_count234",
        )
        .unwrap()
        .into_int_value();
    let count = cx
        .builder
        .build_select(
            below_80,
            i32_ty.const_int(1, false),
            count_234,
            "utf8_count",
        )
        .unwrap()
        .into_int_value();
    ([byte_0, byte_1, byte_2, byte_3], count)
}

fn write_utf8_bytes<'ctx>(
    cx: &CodegenCtx<'ctx>,
    data: PointerValue<'ctx>,
    bytes: [inkwell::values::IntValue<'ctx>; 4],
) {
    let i8_ty = cx.llvm.i8_type();
    let i64_ty = cx.llvm.i64_type();
    for (index, byte) in bytes.into_iter().enumerate() {
        let byte = cx
            .builder
            .build_int_truncate(byte, i8_ty, "utf8_byte")
            .unwrap();
        let slot = unsafe {
            cx.builder
                .build_gep(
                    i8_ty,
                    data,
                    &[i64_ty.const_int(index as u64, false)],
                    "utf8_ptr",
                )
                .unwrap()
        };
        cx.builder.build_store(slot, byte).unwrap();
    }
}

fn fat_pointer_len<'ctx>(
    cx: &CodegenCtx<'ctx>,
    value: BasicValueEnum<'ctx>,
) -> inkwell::values::IntValue<'ctx> {
    cx.builder
        .build_extract_value(value.into_struct_value(), 1, "len")
        .unwrap()
        .into_int_value()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayoutField {
    Size,
    Align,
}

fn lower_type_info<'ctx>(
    cx: &CodegenCtx<'ctx>,
    tcx: &mut TyCtx,
    mir: &Mir,
    ty: Ty,
    field: LayoutField,
) -> BasicValueEnum<'ctx> {
    let (size_bytes, align_bytes) =
        super::layout::compute_size_align(tcx, mir, ty, &mut std::collections::HashSet::new());
    let value = match field {
        LayoutField::Size => size_bytes,
        LayoutField::Align => align_bytes,
    };
    cx.llvm.i64_type().const_int(value, false).into()
}

fn fat_pointer_data<'ctx>(
    cx: &CodegenCtx<'ctx>,
    value: BasicValueEnum<'ctx>,
) -> PointerValue<'ctx> {
    cx.builder
        .build_extract_value(value.into_struct_value(), 0, "data")
        .unwrap()
        .into_pointer_value()
}

fn unit_value<'ctx>(cx: &CodegenCtx<'ctx>) -> BasicValueEnum<'ctx> {
    cx.llvm.struct_type(&[], false).const_zero().into()
}

fn array_elem_of_iso(tcx: &mut TyCtx, ty: Ty) -> Ty {
    let TyKind::Iso(inner) = *tcx.kind(ty) else {
        panic!("codegen: `{ty:?}` is not an `iso` allocation");
    };
    let TyKind::Array { elem, .. } = *tcx.kind(inner) else {
        panic!("codegen: `{ty:?}` does not hold an array");
    };
    elem
}

fn slice_elem(tcx: &mut TyCtx, ty: Ty) -> Ty {
    let peeled = match *tcx.kind(ty) {
        TyKind::Ref { base, .. } | TyKind::Iso(base) => base,
        _ => ty,
    };
    let TyKind::Array { elem, .. } = *tcx.kind(peeled) else {
        panic!("codegen: `{ty:?}` is not a slice");
    };
    elem
}

fn elem_size<'ctx>(
    cx: &mut CodegenCtx<'ctx>,
    tcx: &mut TyCtx,
    mir: &Mir,
    elem: Ty,
) -> inkwell::values::IntValue<'ctx> {
    ty::llvm_type(cx, tcx, mir, elem)
        .size_of()
        .expect("a value's own type is always sized")
}

/// Builds a slice fat pointer from a thin pointer to a fixed array, using the array's length as
/// the slice's length.
fn lower_unsize_slice<'ctx>(
    cx: &CodegenCtx<'ctx>,
    tcx: &mut TyCtx,
    src_ty: Ty,
    val: BasicValueEnum<'ctx>,
) -> BasicValueEnum<'ctx> {
    let (array_ty, _) = peel_indirections(tcx, src_ty);
    let TyKind::Array { len: Some(len), .. } = *tcx.kind(array_ty) else {
        panic!(
            "codegen: an unsizing slice cast's source {src_ty:?} is not a fixed array reference"
        );
    };
    build_fat_pointer(
        cx,
        val.into_pointer_value(),
        cx.llvm.i64_type().const_int(len, false),
    )
}

fn peel_indirections(tcx: &mut TyCtx, ty: Ty) -> (Ty, u32) {
    let mut current = ty;
    let mut count = 0;
    loop {
        current = match tcx.kind(current).clone() {
            TyKind::Ref { base, .. } | TyKind::Iso(base) => base,
            _ => return (current, count),
        };
        count += 1;
    }
}

fn is_str_or_byte_slice_ref(tcx: &TyCtx, ty: Ty) -> bool {
    match tcx.kind(ty) {
        TyKind::Primitive(PrimTy::Str) => true,
        TyKind::Ref { base, .. } | TyKind::Iso(base) => matches!(
            tcx.kind(*base),
            TyKind::Array { elem, len: None } if matches!(tcx.kind(*elem), TyKind::Primitive(PrimTy::U8))
        ),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NumKind {
    Float,
    Signed,
    Unsigned,
}

fn numeric_kind(tcx: &TyCtx, ty: Ty) -> NumKind {
    match tcx.kind(ty) {
        TyKind::Primitive(prim) => match prim {
            PrimTy::F32 | PrimTy::F64 => NumKind::Float,
            PrimTy::I8 | PrimTy::I16 | PrimTy::I32 | PrimTy::I64 => NumKind::Signed,
            PrimTy::U8
            | PrimTy::U16
            | PrimTy::U32
            | PrimTy::U64
            | PrimTy::Usize
            | PrimTy::Bool
            | PrimTy::Char => NumKind::Unsigned,
            PrimTy::Str => unreachable!(
                "str has no numeric representation; str<->&[u8] casts are handled by \
                 is_str_or_byte_slice_ref before numeric_kind is ever consulted"
            ),
        },
        other => unreachable!("Cast{{kind: Primitive}} operand/destination has type {other:?}"),
    }
}

fn lower_float_widen<'ctx>(
    cx: &CodegenCtx<'ctx>,
    val: BasicValueEnum<'ctx>,
    dst_llvm: BasicTypeEnum<'ctx>,
) -> BasicValueEnum<'ctx> {
    cx.builder
        .build_float_cast(val.into_float_value(), dst_llvm.into_float_type(), "cast")
        .unwrap()
        .into()
}

fn lower_float_to_int<'ctx>(
    cx: &CodegenCtx<'ctx>,
    val: BasicValueEnum<'ctx>,
    dst_llvm: BasicTypeEnum<'ctx>,
    signedness: IntegerSignedness,
) -> BasicValueEnum<'ctx> {
    let value = val.into_float_value();
    let int_ty = dst_llvm.into_int_type();
    if signedness == IntegerSignedness::Signed {
        cx.builder
            .build_float_to_signed_int(value, int_ty, "cast")
            .unwrap()
            .into()
    } else {
        cx.builder
            .build_float_to_unsigned_int(value, int_ty, "cast")
            .unwrap()
            .into()
    }
}

fn lower_int_to_float<'ctx>(
    cx: &CodegenCtx<'ctx>,
    val: BasicValueEnum<'ctx>,
    dst_llvm: BasicTypeEnum<'ctx>,
    signedness: IntegerSignedness,
) -> BasicValueEnum<'ctx> {
    let value = val.into_int_value();
    let float_ty = dst_llvm.into_float_type();
    if signedness == IntegerSignedness::Signed {
        cx.builder
            .build_signed_int_to_float(value, float_ty, "cast")
            .unwrap()
            .into()
    } else {
        cx.builder
            .build_unsigned_int_to_float(value, float_ty, "cast")
            .unwrap()
            .into()
    }
}

fn lower_int_cast<'ctx>(
    cx: &CodegenCtx<'ctx>,
    val: BasicValueEnum<'ctx>,
    dst_llvm: BasicTypeEnum<'ctx>,
    signedness: IntegerSignedness,
) -> BasicValueEnum<'ctx> {
    cx.builder
        .build_int_cast_sign_flag(
            val.into_int_value(),
            dst_llvm.into_int_type(),
            signedness.sign_extend(),
            "cast",
        )
        .unwrap()
        .into()
}

fn is_float(tcx: &TyCtx, ty: Ty) -> bool {
    matches!(tcx.kind(ty), TyKind::Primitive(p) if p.is_float())
}

fn is_signed(tcx: &TyCtx, ty: Ty) -> bool {
    match tcx.kind(ty) {
        TyKind::Primitive(prim) if prim.is_integer() => prim.is_signed(),
        // Both are compared as unsigned bit patterns; only comparisons reach codegen because
        // neither declares arithmetic operators.
        TyKind::Primitive(PrimTy::Bool | PrimTy::Char) => false,
        TyKind::Primitive(other) => {
            unreachable!("BinaryOp/UnaryOp operand has non-arithmetic type {other:?}")
        }
        other => unreachable!("BinaryOp/UnaryOp operand has non-primitive type {other:?}"),
    }
}

fn lower_float_binary<'ctx>(
    b: &inkwell::builder::Builder<'ctx>,
    op: BinaryOp,
    l: inkwell::values::FloatValue<'ctx>,
    r: inkwell::values::FloatValue<'ctx>,
) -> BasicValueEnum<'ctx> {
    match op {
        BinaryOp::Add => b.build_float_add(l, r, "add").unwrap().into(),
        BinaryOp::Sub => b.build_float_sub(l, r, "sub").unwrap().into(),
        BinaryOp::Mul => b.build_float_mul(l, r, "mul").unwrap().into(),
        BinaryOp::Div => b.build_float_div(l, r, "div").unwrap().into(),
        BinaryOp::Rem => b.build_float_rem(l, r, "rem").unwrap().into(),
        BinaryOp::Eq => b
            .build_float_compare(FloatPredicate::OEQ, l, r, "eq")
            .unwrap()
            .into(),
        BinaryOp::Ne => b
            .build_float_compare(FloatPredicate::UNE, l, r, "ne")
            .unwrap()
            .into(),
        BinaryOp::Lt => b
            .build_float_compare(FloatPredicate::OLT, l, r, "lt")
            .unwrap()
            .into(),
        BinaryOp::Le => b
            .build_float_compare(FloatPredicate::OLE, l, r, "le")
            .unwrap()
            .into(),
        BinaryOp::Gt => b
            .build_float_compare(FloatPredicate::OGT, l, r, "gt")
            .unwrap()
            .into(),
        BinaryOp::Ge => b
            .build_float_compare(FloatPredicate::OGE, l, r, "ge")
            .unwrap()
            .into(),
        BinaryOp::And | BinaryOp::Or => {
            unreachable!("typeck rejects logical And/Or on a float operand")
        }
    }
}

fn lower_int_binary<'ctx>(
    b: &inkwell::builder::Builder<'ctx>,
    op: BinaryOp,
    signedness: IntegerSignedness,
    l: inkwell::values::IntValue<'ctx>,
    r: inkwell::values::IntValue<'ctx>,
) -> BasicValueEnum<'ctx> {
    let signed = signedness == IntegerSignedness::Signed;
    match op {
        BinaryOp::Add => b.build_int_add(l, r, "add").unwrap().into(),
        BinaryOp::Sub => b.build_int_sub(l, r, "sub").unwrap().into(),
        BinaryOp::Mul => b.build_int_mul(l, r, "mul").unwrap().into(),
        BinaryOp::Div if signed => b.build_int_signed_div(l, r, "div").unwrap().into(),
        BinaryOp::Div => b.build_int_unsigned_div(l, r, "div").unwrap().into(),
        BinaryOp::Rem if signed => b.build_int_signed_rem(l, r, "rem").unwrap().into(),
        BinaryOp::Rem => b.build_int_unsigned_rem(l, r, "rem").unwrap().into(),
        BinaryOp::Eq => b
            .build_int_compare(IntPredicate::EQ, l, r, "eq")
            .unwrap()
            .into(),
        BinaryOp::Ne => b
            .build_int_compare(IntPredicate::NE, l, r, "ne")
            .unwrap()
            .into(),
        BinaryOp::Lt if signed => b
            .build_int_compare(IntPredicate::SLT, l, r, "lt")
            .unwrap()
            .into(),
        BinaryOp::Lt => b
            .build_int_compare(IntPredicate::ULT, l, r, "lt")
            .unwrap()
            .into(),
        BinaryOp::Le if signed => b
            .build_int_compare(IntPredicate::SLE, l, r, "le")
            .unwrap()
            .into(),
        BinaryOp::Le => b
            .build_int_compare(IntPredicate::ULE, l, r, "le")
            .unwrap()
            .into(),
        BinaryOp::Gt if signed => b
            .build_int_compare(IntPredicate::SGT, l, r, "gt")
            .unwrap()
            .into(),
        BinaryOp::Gt => b
            .build_int_compare(IntPredicate::UGT, l, r, "gt")
            .unwrap()
            .into(),
        BinaryOp::Ge if signed => b
            .build_int_compare(IntPredicate::SGE, l, r, "ge")
            .unwrap()
            .into(),
        BinaryOp::Ge => b
            .build_int_compare(IntPredicate::UGE, l, r, "ge")
            .unwrap()
            .into(),
        BinaryOp::And => b.build_and(l, r, "and").unwrap().into(),
        BinaryOp::Or => b.build_or(l, r, "or").unwrap().into(),
    }
}

fn is_dyn_dispatch(tcx: &TyCtx, func: &Operand) -> bool {
    matches!(
        func,
        Operand::Constant(Constant {
            kind: ConstKind::FunDef(FunRef {
                self_ty: Some(self_ty),
                ..
            }),
            ..
        }) if matches!(tcx.kind(*self_ty).clone(), TyKind::Dyn { .. })
    )
}

fn branch_to_target<'ctx>(
    cx: &CodegenCtx<'ctx>,
    blocks: &[inkwell::basic_block::BasicBlock<'ctx>],
    target: Option<crate::mir::BasicBlock>,
) {
    match target {
        Some(t) => {
            cx.builder
                .build_unconditional_branch(blocks[t.index()])
                .unwrap();
        }
        None => {
            cx.builder.build_unreachable().unwrap();
        }
    }
}

fn assert_message_text(msg: &AssertMessage) -> &'static str {
    match msg {
        AssertMessage::Overflow(..) => "arithmetic overflow\n",
        AssertMessage::DivisionByZero(_) => "attempt to divide by zero\n",
        AssertMessage::RemainderByZero(_) => {
            "attempt to calculate the remainder with a divisor of zero\n"
        }
        AssertMessage::BoundsCheck { .. } => "index out of bounds\n",
        AssertMessage::Assert(_) => "assertion failed\n",
        AssertMessage::Panic(_) => "explicit panic\n",
        AssertMessage::Unreachable(_) => "internal error: entered unreachable code\n",
    }
}

pub fn lower_operand<'ctx>(
    cx: &mut CodegenCtx<'ctx>,
    tcx: &mut TyCtx,
    mir: &Mir,
    locals: &HashMap<Local, PointerValue<'ctx>>,
    local_decls: &[LocalDecl],
    operand: &Operand,
) -> BasicValueEnum<'ctx> {
    let mut ctx = BodyCodegenCtx {
        cx,
        mir,
        tcx,
        locals,
        local_decls,
    };
    ctx.lower_operand(operand)
}

struct BodyCodegenCtx<'a, 'ctx> {
    cx: &'a mut CodegenCtx<'ctx>,
    mir: &'a Mir,
    tcx: &'a mut TyCtx,
    locals: &'a HashMap<Local, PointerValue<'ctx>>,
    local_decls: &'a [LocalDecl],
}

impl<'ctx> BodyCodegenCtx<'_, 'ctx> {
    #[allow(clippy::too_many_arguments)]
    fn lower_basic_block(
        &mut self,
        blocks: &[BasicBlock<'ctx>],
        basic_block: &crate::mir::BasicBlockData,
        return_strategy: ReturnStrategy,
    ) {
        for stmt in &basic_block.statements {
            self.lower_statement(stmt);
        }
        self.lower_terminator(blocks, &basic_block.terminator, return_strategy);
    }

    fn unpack_params(
        &mut self,
        body: &Body,
        function: FunctionValue<'ctx>,
        return_strategy: ReturnStrategy,
    ) {
        let mut llvm_idx = usize::from(return_strategy.has_return_slot());
        for local_idx in 1..=body.param_count {
            let decl = &body.local_decls[local_idx];
            let dest = self.locals[&Local::from_usize(local_idx)];
            llvm_idx += self.unpack_param(function, decl.ty, dest, llvm_idx);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn unpack_param(
        &mut self,
        function: FunctionValue<'ctx>,
        ty: Ty,
        dest: PointerValue<'ctx>,
        llvm_idx: usize,
    ) -> usize {
        match ty::classify_abi(self.tcx, ty) {
            ty::AbiClass::Fat => {
                let word0 = function.get_nth_param(llvm_idx as u32).unwrap();
                let word1 = function.get_nth_param((llvm_idx + 1) as u32).unwrap();
                let struct_ty = ty::llvm_type(self.cx, self.tcx, self.mir, ty).into_struct_type();
                let field0 = self
                    .cx
                    .builder
                    .build_struct_gep(struct_ty, dest, 0, "p0")
                    .unwrap();
                self.cx.builder.build_store(field0, word0).unwrap();
                let field1 = self
                    .cx
                    .builder
                    .build_struct_gep(struct_ty, dest, 1, "p1")
                    .unwrap();
                self.cx.builder.build_store(field1, word1).unwrap();
                2
            }
            ty::AbiClass::Indirect => {
                let src = function
                    .get_nth_param(llvm_idx as u32)
                    .unwrap()
                    .into_pointer_value();
                let size = layout::layout_of(self.tcx, self.mir, ty).size;
                self.cx
                    .builder
                    .build_memcpy(
                        dest,
                        8,
                        src,
                        8,
                        self.cx.llvm.i64_type().const_int(size, false),
                    )
                    .unwrap();
                1
            }
            ty::AbiClass::Scalar => {
                let param = function.get_nth_param(llvm_idx as u32).unwrap();
                self.cx.builder.build_store(dest, param).unwrap();
                1
            }
            ty::AbiClass::Void => 0,
        }
    }

    pub fn lower_operand(&mut self, operand: &Operand) -> BasicValueEnum<'ctx> {
        match operand {
            Operand::Constant(constant) => konst::lower_constant(self.cx, self.tcx, constant),
            Operand::Copy(place_) | Operand::Move(place_) => {
                let (ptr, place_ty) = place::lower_place(
                    self.cx,
                    self.tcx,
                    self.mir,
                    self.locals,
                    self.local_decls,
                    place_,
                );
                let llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, place_ty);
                self.cx.builder.build_load(llvm_ty, ptr, "load").unwrap()
            }
        }
    }

    fn lower_statement(&mut self, stmt: &Statement) {
        match &stmt.kind {
            StatementKind::Assign(place_, rvalue) => {
                let (ptr, dest_ty) = place::lower_place(
                    self.cx,
                    self.tcx,
                    self.mir,
                    self.locals,
                    self.local_decls,
                    place_,
                );
                let value = self.lower_rvalue(dest_ty, rvalue);
                self.cx.builder.build_store(ptr, value).unwrap();
            }
            StatementKind::SetDiscriminant {
                place: place_,
                variant,
            } => {
                let (ptr, enum_ty) = place::lower_place(
                    self.cx,
                    self.tcx,
                    self.mir,
                    self.locals,
                    self.local_decls,
                    place_,
                );
                let enum_llvm_ty =
                    ty::llvm_type(self.cx, self.tcx, self.mir, enum_ty).into_struct_type();
                let tag_ptr = self
                    .cx
                    .builder
                    .build_struct_gep(enum_llvm_ty, ptr, 0, "tag")
                    .unwrap();
                let tag_llvm_ty = enum_llvm_ty
                    .get_field_type_at_index(0)
                    .unwrap()
                    .into_int_type();
                let tag_val = tag_llvm_ty.const_int(variant.index() as u64, false);
                self.cx.builder.build_store(tag_ptr, tag_val).unwrap();
            }
            StatementKind::StorageLive(_)
            | StatementKind::StorageDead(_)
            | StatementKind::PlaceMention(_)
            | StatementKind::WithLend(_) => {}
        }
    }

    fn lower_rvalue(&mut self, dest_ty: Ty, rvalue: &Rvalue) -> BasicValueEnum<'ctx> {
        match rvalue {
            Rvalue::Use(operand) => self.lower_operand(operand),
            Rvalue::Ref { place: place_, .. } => self.lower_ref_rvalue(place_),
            Rvalue::BinaryOp(op, lhs, rhs) => {
                let operand_ty = operand_ty(self.tcx, self.local_decls, lhs);
                let lhs_val = self.lower_operand(lhs);
                let rhs_val = self.lower_operand(rhs);
                self.lower_binary_op(*op, operand_ty, lhs_val, rhs_val)
            }
            Rvalue::UnaryOp(op, operand) => {
                let operand_ty = operand_ty(self.tcx, self.local_decls, operand);
                let val = self.lower_operand(operand);
                self.lower_unary_op(*op, operand_ty, val)
            }
            Rvalue::Aggregate(kind, operands)
                if matches!(**kind, crate::mir::AggregateKind::Tuple) && operands.is_empty() =>
            {
                self.cx.llvm.struct_type(&[], false).const_zero().into()
            }
            Rvalue::Aggregate(kind, operands) => self.lower_aggregate(dest_ty, kind, operands),
            Rvalue::CheckedBinaryOp(op, lhs, rhs) => {
                let operand_ty = operand_ty(self.tcx, self.local_decls, lhs);
                let lhs_val = self.lower_operand(lhs);
                let rhs_val = self.lower_operand(rhs);
                self.lower_checked_binary_op(*op, operand_ty, lhs_val, rhs_val)
            }
            Rvalue::Cast {
                operand,
                ty: cast_ty,
                kind,
            } => {
                let val = self.lower_operand(operand);
                match kind {
                    CastKind::ReifyFunPointer => val,
                    CastKind::Primitive => {
                        let src_ty = operand_ty(self.tcx, self.local_decls, operand);
                        self.lower_primitive_cast(src_ty, *cast_ty, val)
                    }
                    CastKind::UnsizeSlice => {
                        let src_ty = operand_ty(self.tcx, self.local_decls, operand);
                        lower_unsize_slice(self.cx, self.tcx, src_ty, val)
                    }
                }
            }
            Rvalue::Unsize { operand, trait_ } => {
                let val = self.lower_operand(operand);
                let concrete = operand_ty(self.tcx, self.local_decls, operand);
                let (concrete, _) = peel_indirections(self.tcx, concrete);
                let trait_args = crate::mir::vtables::trait_args_of_unsized_ty(self.tcx, dest_ty);
                super::vtable::unsize(
                    self.cx,
                    self.tcx,
                    self.mir,
                    val.into_pointer_value(),
                    concrete,
                    *trait_,
                    &trait_args,
                )
            }
            Rvalue::Discriminant(place_) => self.lower_discriminant_rvalue(place_, dest_ty),
            Rvalue::Len(place_) => self.lower_len(place_),
            Rvalue::Replace { place, value } => self.lower_replace(place, value),
            Rvalue::Swap { left, right } => {
                self.lower_swap(left, right);
                self.cx.llvm.struct_type(&[], false).const_zero().into()
            }
            Rvalue::LibcCall { function, args } => self.lower_libc_call(dest_ty, *function, args),
            Rvalue::SizeOf(ty) => {
                lower_type_info(self.cx, self.tcx, self.mir, *ty, LayoutField::Size)
            }
            Rvalue::AlignOf(ty) => {
                lower_type_info(self.cx, self.tcx, self.mir, *ty, LayoutField::Align)
            }
            Rvalue::EncodeUtf8 { value, buffer } => self.lower_encode_utf8(value, buffer),
            Rvalue::StrEq { left, right } => self.lower_str_eq(left, right),
            Rvalue::WriteUninit { place, value } => {
                let (slot, _) = place::lower_place(
                    self.cx,
                    self.tcx,
                    self.mir,
                    self.locals,
                    self.local_decls,
                    place,
                );
                let new = self.lower_operand(value);
                self.cx.builder.build_store(slot, new).unwrap();
                self.cx.llvm.struct_type(&[], false).const_zero().into()
            }
            Rvalue::ReadUninit(place) => {
                let (slot, slot_ty) = place::lower_place(
                    self.cx,
                    self.tcx,
                    self.mir,
                    self.locals,
                    self.local_decls,
                    place,
                );
                let slot_llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, slot_ty);
                self.cx
                    .builder
                    .build_load(slot_llvm_ty, slot, "assume_init")
                    .unwrap()
            }
            Rvalue::AssumeInitRef(place) | Rvalue::AssumeInitMut(place) => {
                let (slot, _) = place::lower_place(
                    self.cx,
                    self.tcx,
                    self.mir,
                    self.locals,
                    self.local_decls,
                    place,
                );
                slot.as_basic_value_enum()
            }
            Rvalue::New(operand) => self.lower_new(operand),
            Rvalue::NewArray { elem, count } => self.lower_new_array(elem, count),
        }
    }
    /// Returns a reference to `place_`, as a thin pointer or a fat pointer when the referent is
    /// unsized.
    fn lower_ref_rvalue(&mut self, place_: &Place) -> BasicValueEnum<'ctx> {
        let ref_place_ty = crate::mir::place_ty(self.tcx, self.local_decls, place_);
        if layout::is_unsized(self.tcx, ref_place_ty) {
            self.lower_fat_ref(place_)
        } else {
            let (ptr, _) = place::lower_place(
                self.cx,
                self.tcx,
                self.mir,
                self.locals,
                self.local_decls,
                place_,
            );
            ptr.as_basic_value_enum()
        }
    }
    /// Returns an enum's tag widened to `dest_ty`'s own integer type.
    fn lower_discriminant_rvalue(&mut self, place_: &Place, dest_ty: Ty) -> BasicValueEnum<'ctx> {
        let (ptr, place_ty) = place::lower_place(
            self.cx,
            self.tcx,
            self.mir,
            self.locals,
            self.local_decls,
            place_,
        );
        let enum_llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, place_ty).into_struct_type();
        let tag_ptr = self
            .cx
            .builder
            .build_struct_gep(enum_llvm_ty, ptr, 0, "tag")
            .unwrap();
        let tag_llvm_ty = enum_llvm_ty.get_field_type_at_index(0).unwrap();
        let tag = self
            .cx
            .builder
            .build_load(tag_llvm_ty, tag_ptr, "discr")
            .unwrap();
        let discr_llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, dest_ty).into_int_type();
        self.cx
            .builder
            .build_int_z_extend_or_bit_cast(tag.into_int_value(), discr_llvm_ty, "discr.widen")
            .unwrap()
            .into()
    }
    /// Returns the address of the fat pointer stored for `place_`, whether `place_` is a fat value
    /// itself or an unsized value reached by dereferencing one.
    fn lower_fat_place_addr(&mut self, place_: &Place) -> PointerValue<'ctx> {
        let ty = crate::mir::place_ty(self.tcx, self.local_decls, place_);
        if is_fat_value(self.tcx, ty) {
            return place::lower_place(
                self.cx,
                self.tcx,
                self.mir,
                self.locals,
                self.local_decls,
                place_,
            )
            .0;
        }

        if layout::is_unsized(self.tcx, ty)
            && let Some((last, prefix)) = place_.projections.split_last()
            && matches!(last, Projection::Deref)
        {
            let prefix = Place {
                local: place_.local,
                projections: prefix.to_vec(),
            };
            return place::lower_place(
                self.cx,
                self.tcx,
                self.mir,
                self.locals,
                self.local_decls,
                &prefix,
            )
            .0;
        }

        panic!("lower_fat_place_addr: {ty:?} at {place_:?} has no fat pointer");
    }
    /// Lowers one of the C library calls.
    #[allow(clippy::too_many_arguments)]
    fn lower_libc_call(
        &mut self,
        dest_ty: Ty,
        function: LibcFunction,
        args: &[Operand],
    ) -> BasicValueEnum<'ctx> {
        let mut call = LibcCall {
            cx: self.cx,
            tcx: self.tcx,
            mir: self.mir,
            locals: self.locals,
            local_decls: self.local_decls,
            dest_ty,
            args,
        };
        call.lower(function)
    }

    fn lower_encode_utf8(&mut self, value: &Operand, buffer: &Operand) -> BasicValueEnum<'ctx> {
        let code_point = self.lower_operand(value).into_int_value();
        let buffer_value = self.lower_operand(buffer);
        let data = fat_pointer_data(self.cx, buffer_value);
        let (bytes, count) = encode_utf8_bytes(self.cx, code_point);
        write_utf8_bytes(self.cx, data, bytes);
        self.cx
            .builder
            .build_int_z_extend(count, self.cx.llvm.i64_type(), "utf8_len")
            .unwrap()
            .into()
    }

    fn lower_str_eq(&mut self, left: &Operand, right: &Operand) -> BasicValueEnum<'ctx> {
        let left_value = self.lower_operand(left);
        let right_value = self.lower_operand(right);
        let left_data = fat_pointer_data(self.cx, left_value);
        let right_data = fat_pointer_data(self.cx, right_value);
        let left_len = fat_pointer_len(self.cx, left_value);
        let right_len = fat_pointer_len(self.cx, right_value);

        let len_eq = self
            .cx
            .builder
            .build_int_compare(IntPredicate::EQ, left_len, right_len, "str_len_eq")
            .unwrap();
        let len_lt = self
            .cx
            .builder
            .build_int_compare(IntPredicate::ULT, left_len, right_len, "str_len_lt")
            .unwrap();
        let min_len = self
            .cx
            .builder
            .build_select(len_lt, left_len, right_len, "str_min_len")
            .unwrap()
            .into_int_value();
        let compared = self
            .cx
            .builder
            .build_call(
                self.cx.libc.memcmp,
                &[left_data.into(), right_data.into(), min_len.into()],
                "str_memcmp",
            )
            .unwrap()
            .try_as_basic_value()
            .unwrap_basic()
            .into_int_value();
        let bytes_eq = self
            .cx
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                compared,
                self.cx.llvm.i32_type().const_int(0, false),
                "str_bytes_eq",
            )
            .unwrap();
        self.cx
            .builder
            .build_and(len_eq, bytes_eq, "str_eq")
            .unwrap()
            .into()
    }

    fn dyn_method_fn_type(&mut self, sig_ty: Ty) -> inkwell::types::FunctionType<'ctx> {
        let TyKind::Fun { params, ret } = self.tcx.kind(sig_ty).clone() else {
            panic!("codegen: a dyn call operand's type {sig_ty:?} is not a function signature");
        };
        let ptr_ty = self.cx.llvm.ptr_type(Default::default());
        let mut param_llvm: Vec<BasicMetadataTypeEnum<'ctx>> = Vec::new();
        param_llvm.push(ptr_ty.into());
        for param in params.iter().skip(1) {
            ty::push_param_types(self.cx, self.tcx, self.mir, *param, &mut param_llvm);
        }
        let ret_ty = ret.unwrap_or_else(|| self.tcx.unit());
        match ty::classify_abi(self.tcx, ret_ty) {
            ty::AbiClass::Void => self.cx.llvm.void_type().fn_type(&param_llvm, false),
            ty::AbiClass::Indirect => {
                let mut params = vec![ptr_ty.into()];
                params.extend(param_llvm);
                self.cx.llvm.void_type().fn_type(&params, false)
            }
            _ => ty::llvm_type(self.cx, self.tcx, self.mir, ret_ty).fn_type(&param_llvm, false),
        }
    }

    fn lower_fat_ref(&mut self, place_: &Place) -> BasicValueEnum<'ctx> {
        let fat_addr = self.lower_fat_place_addr(place_);
        let fat_pointer_ty = fat_pointer_type(self.cx);
        let ptr_field = self
            .cx
            .builder
            .build_struct_gep(fat_pointer_ty, fat_addr, 0, "data_ptr_slot")
            .unwrap();
        let data_ptr = self
            .cx
            .builder
            .build_load(
                self.cx.llvm.ptr_type(Default::default()),
                ptr_field,
                "data_ptr",
            )
            .unwrap();
        let len_field = self
            .cx
            .builder
            .build_struct_gep(fat_pointer_ty, fat_addr, 1, "len_slot")
            .unwrap();
        let len = self
            .cx
            .builder
            .build_load(self.cx.llvm.i64_type(), len_field, "len")
            .unwrap()
            .into_int_value();
        build_fat_pointer(self.cx, data_ptr.into_pointer_value(), len)
    }
    /// Stores `value` into `place`, yielding the value the place held.
    fn lower_replace(&mut self, place: &Place, value: &Operand) -> BasicValueEnum<'ctx> {
        let (slot, slot_ty) = place::lower_place(
            self.cx,
            self.tcx,
            self.mir,
            self.locals,
            self.local_decls,
            place,
        );
        let slot_llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, slot_ty);
        let old = self
            .cx
            .builder
            .build_load(slot_llvm_ty, slot, "replace_old")
            .unwrap();
        let new = self.lower_operand(value);
        self.cx.builder.build_store(slot, new).unwrap();
        old
    }
    /// Exchanges the values the two places hold.
    fn lower_swap(&mut self, left: &Place, right: &Place) {
        let (left_ptr, left_ty) = place::lower_place(
            self.cx,
            self.tcx,
            self.mir,
            self.locals,
            self.local_decls,
            left,
        );
        let (right_ptr, right_ty) = place::lower_place(
            self.cx,
            self.tcx,
            self.mir,
            self.locals,
            self.local_decls,
            right,
        );
        let left_llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, left_ty);
        let right_llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, right_ty);
        let left_value = self
            .cx
            .builder
            .build_load(left_llvm_ty, left_ptr, "swap_left")
            .unwrap();
        let right_value = self
            .cx
            .builder
            .build_load(right_llvm_ty, right_ptr, "swap_right")
            .unwrap();
        self.cx.builder.build_store(left_ptr, right_value).unwrap();
        self.cx.builder.build_store(right_ptr, left_value).unwrap();
    }

    fn lower_len(&mut self, place_: &Place) -> BasicValueEnum<'ctx> {
        if place_.projections.is_empty()
            && let TyKind::Array { len: Some(n), .. } = self
                .tcx
                .kind(self.local_decls[place_.local.index()].ty)
                .clone()
        {
            return self.cx.llvm.i64_type().const_int(n, false).into();
        }
        let fat_addr = self.lower_fat_place_addr(place_);
        let fat_pointer_ty = fat_pointer_type(self.cx);
        let len_field = self
            .cx
            .builder
            .build_struct_gep(fat_pointer_ty, fat_addr, 1, "len_slot")
            .unwrap();
        self.cx
            .builder
            .build_load(self.cx.llvm.i64_type(), len_field, "len")
            .unwrap()
    }

    fn lower_primitive_cast(
        &mut self,
        src_ty: Ty,
        dst_ty: Ty,
        val: BasicValueEnum<'ctx>,
    ) -> BasicValueEnum<'ctx> {
        if is_str_or_byte_slice_ref(self.tcx, src_ty) && is_str_or_byte_slice_ref(self.tcx, dst_ty)
        {
            return val;
        }
        let dst_llvm = ty::llvm_type(self.cx, self.tcx, self.mir, dst_ty);
        match (
            numeric_kind(self.tcx, src_ty),
            numeric_kind(self.tcx, dst_ty),
        ) {
            (NumKind::Float, NumKind::Float) => lower_float_widen(self.cx, val, dst_llvm),
            (NumKind::Float, NumKind::Signed) => {
                lower_float_to_int(self.cx, val, dst_llvm, IntegerSignedness::Signed)
            }
            (NumKind::Float, NumKind::Unsigned) => {
                lower_float_to_int(self.cx, val, dst_llvm, IntegerSignedness::Unsigned)
            }
            (NumKind::Signed, NumKind::Float) => {
                lower_int_to_float(self.cx, val, dst_llvm, IntegerSignedness::Signed)
            }
            (NumKind::Unsigned, NumKind::Float) => {
                lower_int_to_float(self.cx, val, dst_llvm, IntegerSignedness::Unsigned)
            }
            (NumKind::Signed, _) => {
                lower_int_cast(self.cx, val, dst_llvm, IntegerSignedness::Signed)
            }
            (NumKind::Unsigned, _) => {
                lower_int_cast(self.cx, val, dst_llvm, IntegerSignedness::Unsigned)
            }
        }
    }

    fn lower_checked_binary_op(
        &mut self,
        op: BinaryOp,
        ty: Ty,
        lhs: BasicValueEnum<'ctx>,
        rhs: BasicValueEnum<'ctx>,
    ) -> BasicValueEnum<'ctx> {
        let signed = is_signed(self.tcx, ty);
        let name = match (op, signed) {
            (BinaryOp::Add, true) => "llvm.sadd.with.overflow",
            (BinaryOp::Add, false) => "llvm.uadd.with.overflow",
            (BinaryOp::Sub, true) => "llvm.ssub.with.overflow",
            (BinaryOp::Sub, false) => "llvm.usub.with.overflow",
            (BinaryOp::Mul, true) => "llvm.smul.with.overflow",
            (BinaryOp::Mul, false) => "llvm.umul.with.overflow",
            _ => unreachable!("CheckedBinaryOp only ever carries Add/Sub/Mul, got {op:?}"),
        };
        let int_ty = lhs.into_int_value().get_type();
        let intrinsic =
            Intrinsic::find(name).unwrap_or_else(|| panic!("no such LLVM intrinsic {name}"));
        let function = intrinsic
            .get_declaration(&self.cx.module, &[int_ty.into()])
            .unwrap_or_else(|| panic!("failed to declare intrinsic {name}"));
        let call = self
            .cx
            .builder
            .build_call(function, &[lhs.into(), rhs.into()], "checked")
            .unwrap();
        call.try_as_basic_value().unwrap_basic()
    }
    #[allow(clippy::too_many_arguments)]
    fn lower_aggregate(
        &mut self,
        dest_ty: Ty,
        kind: &AggregateKind,
        operands: &[Operand],
    ) -> BasicValueEnum<'ctx> {
        match kind {
            AggregateKind::Tuple | AggregateKind::Array => {
                let agg_llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, dest_ty);
                let mut agg: BasicValueEnum<'ctx> = match agg_llvm_ty {
                    BasicTypeEnum::StructType(t) => t.get_undef().into(),
                    BasicTypeEnum::ArrayType(t) => t.get_undef().into(),
                    other => {
                        unreachable!("Tuple/Array aggregate has non-aggregate LLVM type {other:?}")
                    }
                };
                for (i, operand) in operands.iter().enumerate() {
                    let val = self.lower_operand(operand);
                    agg = self.insert_aggregate_field(agg, val, i as u32);
                }
                agg
            }
            AggregateKind::Adt { def, variant } => {
                self.lower_adt_aggregate(dest_ty, *def, *variant, operands)
            }
            AggregateKind::Closure { def, args, self_ty } => {
                let captures: Vec<(BasicValueEnum<'ctx>, Ty)> = operands
                    .iter()
                    .map(|operand| {
                        let ty = operand_ty(self.tcx, self.local_decls, operand);
                        let value = self.lower_operand(operand);
                        (value, ty)
                    })
                    .collect();
                super::closure::build_closure_value(
                    self.cx, self.tcx, self.mir, *def, args, *self_ty, &captures,
                )
            }
        }
    }

    fn insert_aggregate_field(
        &mut self,
        agg: BasicValueEnum<'ctx>,
        val: BasicValueEnum<'ctx>,
        index: u32,
    ) -> BasicValueEnum<'ctx> {
        match agg {
            BasicValueEnum::StructValue(s) => self
                .cx
                .builder
                .build_insert_value(s, val, index, "field")
                .unwrap()
                .into_struct_value()
                .into(),
            BasicValueEnum::ArrayValue(a) => self
                .cx
                .builder
                .build_insert_value(a, val, index, "elem")
                .unwrap()
                .into_array_value()
                .into(),
            other => unreachable!("Tuple/Array aggregate produced a non-aggregate value {other:?}"),
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn lower_adt_aggregate(
        &mut self,
        dest_ty: Ty,
        def: DefId,
        variant: VariantIdx,
        operands: &[Operand],
    ) -> BasicValueEnum<'ctx> {
        match self.tcx.enum_variant_count(def) {
            None => self.lower_struct_aggregate(dest_ty, operands),
            Some(_) => self.lower_enum_aggregate(dest_ty, variant, operands),
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn lower_struct_aggregate(
        &mut self,
        dest_ty: Ty,
        operands: &[Operand],
    ) -> BasicValueEnum<'ctx> {
        let struct_llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, dest_ty).into_struct_type();
        let mut agg = struct_llvm_ty.get_undef();
        for (i, operand) in operands.iter().enumerate() {
            let val = self.lower_operand(operand);
            agg = self
                .cx
                .builder
                .build_insert_value(agg, val, i as u32, "field")
                .unwrap()
                .into_struct_value();
        }
        agg.into()
    }
    #[allow(clippy::too_many_arguments)]
    fn lower_enum_aggregate(
        &mut self,
        dest_ty: Ty,
        variant: VariantIdx,
        operands: &[Operand],
    ) -> BasicValueEnum<'ctx> {
        let enum_layout = layout::layout_of(self.tcx, self.mir, dest_ty);
        let tag_llvm_ty = ty::tag_llvm_type(
            self.cx,
            enum_layout
                .tag_ty
                .expect("an enum's own layout always has a tag"),
        );
        let tag_size = tag_llvm_ty.get_bit_width() as u64 / 8;
        let pad_bytes = enum_layout.payload_offset - tag_size;
        let tag_val = tag_llvm_ty.const_int(variant.index() as u64, false);

        let payload = self.build_variant_payload(operands);
        let payload_ty = payload.get_type();
        let pad_ty = self.cx.llvm.i8_type().array_type(pad_bytes as u32);

        let outer_ty = self.cx.llvm.struct_type(
            &[tag_llvm_ty.into(), pad_ty.into(), payload_ty.into()],
            false,
        );
        let mut outer = outer_ty.get_undef();
        outer = self
            .cx
            .builder
            .build_insert_value(outer, tag_val, 0, "tag")
            .unwrap()
            .into_struct_value();
        outer = self
            .cx
            .builder
            .build_insert_value(outer, payload, 2, "payload")
            .unwrap()
            .into_struct_value();
        outer.into()
    }
    /// Returns a variant's payload as an LLVM struct, one field per operand.
    fn build_variant_payload(
        &mut self,
        operands: &[Operand],
    ) -> inkwell::values::StructValue<'ctx> {
        let field_vals: Vec<BasicValueEnum<'ctx>> =
            operands.iter().map(|op| self.lower_operand(op)).collect();
        let field_types: Vec<BasicTypeEnum<'ctx>> =
            field_vals.iter().map(BasicValueEnum::get_type).collect();
        let payload_ty = self.cx.llvm.struct_type(&field_types, false);
        let mut payload = payload_ty.get_undef();
        for (i, val) in field_vals.into_iter().enumerate() {
            payload = self
                .cx
                .builder
                .build_insert_value(payload, val, i as u32, "payload_field")
                .unwrap()
                .into_struct_value();
        }
        payload
    }

    fn lower_new(&mut self, operand: &Operand) -> BasicValueEnum<'ctx> {
        let elem_ty = operand_ty(self.tcx, self.local_decls, operand);
        let val = self.lower_operand(operand);
        let elem_llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, elem_ty);
        let size = elem_llvm_ty
            .size_of()
            .expect("a value's own type is always sized");
        let call = self
            .cx
            .builder
            .build_call(self.cx.libc.malloc, &[size.into()], "new")
            .unwrap();
        let ptr = call
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        self.cx.builder.build_store(ptr, val).unwrap();
        ptr.as_basic_value_enum()
    }

    fn lower_new_array(&mut self, elem: &Operand, count: &Operand) -> BasicValueEnum<'ctx> {
        let elem_ty = operand_ty(self.tcx, self.local_decls, elem);
        let elem_val = self.lower_operand(elem);
        let elem_llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, elem_ty);
        let elem_size = elem_llvm_ty
            .size_of()
            .expect("a value's own type is always sized");
        let count_val = self.lower_operand(count).into_int_value();
        let total_size = self
            .cx
            .builder
            .build_int_mul(elem_size, count_val, "size")
            .unwrap();

        let call = self
            .cx
            .builder
            .build_call(self.cx.libc.malloc, &[total_size.into()], "newarray")
            .unwrap();
        let data_ptr = call
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();

        self.build_fill_loop(data_ptr, elem_llvm_ty, count_val, elem_val);

        build_fat_pointer(self.cx, data_ptr, count_val)
    }

    fn build_fill_loop(
        &mut self,
        data_ptr: PointerValue<'ctx>,
        elem_llvm_ty: BasicTypeEnum<'ctx>,
        count: inkwell::values::IntValue<'ctx>,
        elem_val: BasicValueEnum<'ctx>,
    ) {
        let function = self
            .cx
            .builder
            .get_insert_block()
            .unwrap()
            .get_parent()
            .unwrap();
        let header = self.cx.llvm.append_basic_block(function, "newarray.header");
        let body = self.cx.llvm.append_basic_block(function, "newarray.body");
        let exit = self.cx.llvm.append_basic_block(function, "newarray.exit");

        let i64_ty = self.cx.llvm.i64_type();
        let index_alloca = self.cx.builder.build_alloca(i64_ty, "newarray.i").unwrap();
        self.cx
            .builder
            .build_store(index_alloca, i64_ty.const_zero())
            .unwrap();
        self.cx.builder.build_unconditional_branch(header).unwrap();

        self.cx.builder.position_at_end(header);
        let i = self
            .cx
            .builder
            .build_load(i64_ty, index_alloca, "i")
            .unwrap()
            .into_int_value();
        let cond = self
            .cx
            .builder
            .build_int_compare(IntPredicate::ULT, i, count, "cond")
            .unwrap();
        self.cx
            .builder
            .build_conditional_branch(cond, body, exit)
            .unwrap();

        self.cx.builder.position_at_end(body);
        let elem_ptr = unsafe {
            self.cx
                .builder
                .build_gep(elem_llvm_ty, data_ptr, &[i], "elem_ptr")
                .unwrap()
        };
        self.cx.builder.build_store(elem_ptr, elem_val).unwrap();
        let next = self
            .cx
            .builder
            .build_int_add(i, i64_ty.const_int(1, false), "next")
            .unwrap();
        self.cx.builder.build_store(index_alloca, next).unwrap();
        self.cx.builder.build_unconditional_branch(header).unwrap();

        self.cx.builder.position_at_end(exit);
    }

    fn lower_binary_op(
        &mut self,
        op: BinaryOp,
        ty: Ty,
        lhs: BasicValueEnum<'ctx>,
        rhs: BasicValueEnum<'ctx>,
    ) -> BasicValueEnum<'ctx> {
        let b = &self.cx.builder;
        if is_float(self.tcx, ty) {
            lower_float_binary(b, op, lhs.into_float_value(), rhs.into_float_value())
        } else {
            let signedness = if is_signed(self.tcx, ty) {
                IntegerSignedness::Signed
            } else {
                IntegerSignedness::Unsigned
            };
            lower_int_binary(
                b,
                op,
                signedness,
                lhs.into_int_value(),
                rhs.into_int_value(),
            )
        }
    }

    fn lower_unary_op(
        &mut self,
        op: UnaryOp,
        ty: Ty,
        val: BasicValueEnum<'ctx>,
    ) -> BasicValueEnum<'ctx> {
        match op {
            UnaryOp::Neg if is_float(self.tcx, ty) => self
                .cx
                .builder
                .build_float_neg(val.into_float_value(), "neg")
                .unwrap()
                .into(),
            UnaryOp::Neg => self
                .cx
                .builder
                .build_int_neg(val.into_int_value(), "neg")
                .unwrap()
                .into(),
            UnaryOp::Not => self
                .cx
                .builder
                .build_not(val.into_int_value(), "not")
                .unwrap()
                .into(),
            UnaryOp::Deref => unreachable!("Rvalue::UnaryOp never carries Deref; see Place::Deref"),
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn lower_terminator(
        &mut self,
        blocks: &[inkwell::basic_block::BasicBlock<'ctx>],
        terminator: &Terminator,
        return_strategy: ReturnStrategy,
    ) {
        match &terminator.kind {
            TerminatorKind::Goto { target } => branch_to_target(self.cx, blocks, Some(*target)),
            TerminatorKind::Return => self.lower_return(return_strategy),
            TerminatorKind::SwitchInt { discr, targets } => {
                self.lower_switch_int(blocks, discr, targets);
            }
            TerminatorKind::Call {
                func,
                args,
                destination,
                target,
            } => {
                self.lower_call(blocks, func, args, destination, *target);
            }
            TerminatorKind::Assert {
                cond,
                expected,
                msg,
                target,
            } => {
                self.lower_assert_terminator(blocks, cond, *expected, msg, *target);
            }
            TerminatorKind::Unreachable => {
                self.cx.builder.build_unreachable().unwrap();
            }
            TerminatorKind::Drop {
                place,
                target,
                structural,
            } => {
                self.lower_drop_terminator(blocks, place, *target, false, *structural);
            }
            TerminatorKind::DropIso { place, target } => {
                self.lower_drop_terminator(blocks, place, *target, true, false);
            }
        }
    }

    fn lower_return(&mut self, return_strategy: ReturnStrategy) {
        if return_strategy.has_return_slot()
            || matches!(
                ty::classify_abi(self.tcx, self.local_decls[0].ty),
                ty::AbiClass::Void
            )
        {
            self.cx.builder.build_return(None).unwrap();
            return;
        }
        let llvm_ty = ty::llvm_type(self.cx, self.tcx, self.mir, self.local_decls[0].ty);
        let val = self
            .cx
            .builder
            .build_load(llvm_ty, self.locals[&Local::RETURN_PLACE], "ret")
            .unwrap();
        self.cx.builder.build_return(Some(&val)).unwrap();
    }
    #[allow(clippy::too_many_arguments)]
    fn lower_switch_int(
        &mut self,
        blocks: &[inkwell::basic_block::BasicBlock<'ctx>],
        discr: &Operand,
        targets: &crate::mir::SwitchTargets,
    ) {
        let discr_val = self.lower_operand(discr).into_int_value();
        let int_ty = discr_val.get_type();
        let cases: Vec<_> = targets
            .values
            .iter()
            .map(|&(v, target)| (int_ty.const_int(v as u64, false), blocks[target.index()]))
            .collect();
        self.cx
            .builder
            .build_switch(discr_val, blocks[targets.otherwise.index()], &cases)
            .unwrap();
    }
    #[allow(clippy::too_many_arguments)]
    fn lower_assert_terminator(
        &mut self,
        blocks: &[inkwell::basic_block::BasicBlock<'ctx>],
        cond: &Operand,
        expected: bool,
        msg: &AssertMessage,
        target: crate::mir::BasicBlock,
    ) {
        let cond_val = self.lower_operand(cond).into_int_value();
        let function = self
            .cx
            .builder
            .get_insert_block()
            .unwrap()
            .get_parent()
            .unwrap();
        let ok_block = blocks[target.index()];
        let fail_block = self.cx.llvm.append_basic_block(function, "assert.fail");
        let (then_block, else_block) = if expected {
            (ok_block, fail_block)
        } else {
            (fail_block, ok_block)
        };
        self.cx
            .builder
            .build_conditional_branch(cond_val, then_block, else_block)
            .unwrap();

        self.cx.builder.position_at_end(fail_block);
        self.lower_assert_failure(msg);
    }
    #[allow(clippy::too_many_arguments)]
    fn lower_drop_terminator(
        &mut self,
        blocks: &[inkwell::basic_block::BasicBlock<'ctx>],
        place: &Place,
        target: crate::mir::BasicBlock,
        iso: bool,
        structural: bool,
    ) {
        let (place_ptr, place_ty) = place::lower_place(
            self.cx,
            self.tcx,
            self.mir,
            self.locals,
            self.local_decls,
            place,
        );
        if iso {
            super::drop::free_iso_shallow(self.cx, self.tcx, place_ptr, place_ty);
        } else if structural {
            super::drop::emit_structural_drop_glue(
                self.cx, self.tcx, self.mir, place_ptr, place_ty,
            );
        } else {
            super::drop::emit_drop_glue(self.cx, self.tcx, self.mir, place_ptr, place_ty);
        }
        branch_to_target(self.cx, blocks, Some(target));
    }
    #[allow(clippy::too_many_arguments)]
    fn lower_call(
        &mut self,
        blocks: &[inkwell::basic_block::BasicBlock<'ctx>],
        func: &Operand,
        args: &[Operand],
        destination: &Place,
        target: Option<crate::mir::BasicBlock>,
    ) {
        let (dest_ptr, dest_ty) = place::lower_place(
            self.cx,
            self.tcx,
            self.mir,
            self.locals,
            self.local_decls,
            destination,
        );
        let indirect_return = matches!(ty::classify_abi(self.tcx, dest_ty), ty::AbiClass::Indirect);
        let dyn_dispatch = is_dyn_dispatch(self.tcx, func);

        let dyn_receiver = dyn_dispatch.then(|| self.lower_operand(&args[0]).into_struct_value());

        let mut arg_vals =
            self.collect_call_arguments(args, dyn_dispatch, indirect_return, dest_ptr);

        let call_site = self.emit_call_site(
            func,
            dyn_dispatch,
            dyn_receiver,
            indirect_return,
            &mut arg_vals,
        );

        if !indirect_return && let Some(ret_val) = call_site.try_as_basic_value().basic() {
            self.cx.builder.build_store(dest_ptr, ret_val).unwrap();
        }

        branch_to_target(self.cx, blocks, target);
    }
    /// Returns the LLVM arguments for a call: the indirect-return slot first when `indirect_return`,
    /// then each written argument (skipping the receiver when `dyn_dispatch` lowers it separately).
    #[allow(clippy::too_many_arguments)]
    fn collect_call_arguments(
        &mut self,
        args: &[Operand],
        dyn_dispatch: bool,
        indirect_return: bool,
        dest_ptr: PointerValue<'ctx>,
    ) -> Vec<BasicMetadataValueEnum<'ctx>> {
        let mut arg_vals: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
        if indirect_return {
            arg_vals.push(dest_ptr.into());
        }
        let written_args = if dyn_dispatch { &args[1..] } else { args };
        for arg in written_args {
            let arg_ty = operand_ty(self.tcx, self.local_decls, arg);
            self.push_call_arg(arg, arg_ty, &mut arg_vals);
        }
        arg_vals
    }
    #[allow(clippy::too_many_arguments)]
    fn emit_call_site(
        &mut self,
        func: &Operand,
        dyn_dispatch: bool,
        dyn_receiver: Option<inkwell::values::StructValue<'ctx>>,
        indirect_return: bool,
        arg_vals: &mut Vec<BasicMetadataValueEnum<'ctx>>,
    ) -> inkwell::values::CallSiteValue<'ctx> {
        if dyn_dispatch {
            return self.emit_dyn_call(func, dyn_receiver, indirect_return, arg_vals);
        }
        if let Operand::Constant(Constant {
            kind: ConstKind::FunDef(fun),
            ..
        }) = func
        {
            return self.emit_direct_call(fun, arg_vals);
        }
        self.emit_indirect_call(func, indirect_return, arg_vals)
    }

    fn emit_dyn_call(
        &mut self,
        func: &Operand,
        dyn_receiver: Option<inkwell::values::StructValue<'ctx>>,
        indirect_return: bool,
        arg_vals: &mut [BasicMetadataValueEnum<'ctx>],
    ) -> inkwell::values::CallSiteValue<'ctx> {
        let Operand::Constant(Constant {
            kind: ConstKind::FunDef(fun),
            ty: sig_ty,
            ..
        }) = func
        else {
            unreachable!("dyn dispatch is only decided on a FunDef constant");
        };
        let receiver = dyn_receiver.expect("a dyn call carries its fat receiver");
        let fn_type = self.dyn_method_fn_type(*sig_ty);
        let (_, index) = fun.trait_method.unwrap_or_else(|| {
            panic!(
                "codegen: {:?} is not a trait method with a vtable slot",
                fun.def
            )
        });
        let (leading, rest) = arg_vals.split_at(usize::from(indirect_return));
        super::vtable::call_dyn_method(
            self.cx,
            receiver.into(),
            usize::try_from(index).expect("a vtable slot fits a usize"),
            fn_type,
            leading,
            rest,
        )
    }

    fn emit_direct_call(
        &mut self,
        fun: &FunRef,
        arg_vals: &[BasicMetadataValueEnum<'ctx>],
    ) -> inkwell::values::CallSiteValue<'ctx> {
        let instance = Instance {
            def: fun.def,
            any_mode: fun.any_mode,
            args: fun.args.clone(),
            self_ty: fun.self_ty,
        };
        let name = self.cx.mangle(self.tcx, &instance);
        let function = *self
            .cx
            .functions
            .get(&name)
            .unwrap_or_else(|| panic!("no codegen instance named `{name}` for {instance:?}"));
        self.cx
            .builder
            .build_call(function, arg_vals, "call")
            .unwrap()
    }
    #[allow(clippy::too_many_arguments)]
    fn emit_indirect_call(
        &mut self,
        func: &Operand,
        indirect_return: bool,
        arg_vals: &mut Vec<BasicMetadataValueEnum<'ctx>>,
    ) -> inkwell::values::CallSiteValue<'ctx> {
        let callee = self.lower_operand(func).into_struct_value();
        let (code, env) = super::closure::unpack(self.cx, callee);
        arg_vals.insert(usize::from(indirect_return), env.into());
        let func_ty = operand_ty(self.tcx, self.local_decls, func);
        let fn_type = self.indirect_fn_type(func_ty);
        self.cx
            .builder
            .build_indirect_call(fn_type, code, arg_vals, "call")
            .unwrap()
    }
    #[allow(clippy::too_many_arguments)]
    fn push_call_arg(
        &mut self,
        operand: &Operand,
        arg_ty: Ty,
        out: &mut Vec<BasicMetadataValueEnum<'ctx>>,
    ) {
        match ty::classify_abi(self.tcx, arg_ty) {
            ty::AbiClass::Void => {}
            ty::AbiClass::Fat => {
                let val = self.lower_operand(operand).into_struct_value();
                let word0 = self.cx.builder.build_extract_value(val, 0, "arg0").unwrap();
                let word1 = self.cx.builder.build_extract_value(val, 1, "arg1").unwrap();
                out.push(word0.into());
                out.push(word1.into());
            }
            ty::AbiClass::Indirect => match operand {
                Operand::Copy(place_) | Operand::Move(place_) => {
                    let (ptr, _) = place::lower_place(
                        self.cx,
                        self.tcx,
                        self.mir,
                        self.locals,
                        self.local_decls,
                        place_,
                    );
                    out.push(ptr.into());
                }
                Operand::Constant(_) => panic!(
                    "an Indirect-classed Call argument is always a place in current MIR lowering, \
                 never a bare Constant"
                ),
            },
            ty::AbiClass::Scalar => {
                let val = self.lower_operand(operand);
                out.push(val.into());
            }
        }
    }

    fn indirect_fn_type(&mut self, fn_ty: Ty) -> FunctionType<'ctx> {
        let (params, ret) = match self.tcx.kind(fn_ty).clone() {
            TyKind::Fun { params, ret } => (params, ret),
            other => panic!("indirect call target has non-function type {other:?}"),
        };
        let ret_ty = ret.unwrap_or_else(|| self.tcx.unit());

        let mut param_llvm: Vec<BasicMetadataTypeEnum<'ctx>> =
            vec![self.cx.llvm.ptr_type(Default::default()).into()];
        for &param in &params {
            self.push_call_param_type(param, &mut param_llvm);
        }

        match ty::classify_abi(self.tcx, ret_ty) {
            ty::AbiClass::Void => self.cx.llvm.void_type().fn_type(&param_llvm, false),
            ty::AbiClass::Indirect => {
                let mut params_llvm = vec![self.cx.llvm.ptr_type(Default::default()).into()];
                params_llvm.extend(param_llvm);
                self.cx.llvm.void_type().fn_type(&params_llvm, false)
            }
            _ => ty::llvm_type(self.cx, self.tcx, self.mir, ret_ty).fn_type(&param_llvm, false),
        }
    }

    fn push_call_param_type(&mut self, ty: Ty, out: &mut Vec<BasicMetadataTypeEnum<'ctx>>) {
        match ty::classify_abi(self.tcx, ty) {
            ty::AbiClass::Void => {}
            ty::AbiClass::Fat => {
                out.push(self.cx.llvm.ptr_type(Default::default()).into());
                out.push(self.cx.llvm.i64_type().into());
            }
            ty::AbiClass::Indirect => out.push(self.cx.llvm.ptr_type(Default::default()).into()),
            ty::AbiClass::Scalar => out.push(ty::llvm_type(self.cx, self.tcx, self.mir, ty).into()),
        }
    }

    fn lower_assert_failure(&mut self, msg: &AssertMessage) {
        match msg.user_message() {
            Some(operand) => self.write_user_assert_message(operand),
            None => self.write_static_assert_message(msg),
        }
        self.cx
            .builder
            .build_call(self.cx.libc.abort, &[], "abort")
            .unwrap();
        self.cx.builder.build_unreachable().unwrap();
    }
    /// Writes the message carried by the assertion's own operand to standard error.
    fn write_user_assert_message(&mut self, operand: &Operand) {
        let fd = self.cx.llvm.i32_type().const_int(2, false);
        let value = self.lower_operand(operand).into_struct_value();
        let ptr = self
            .cx
            .builder
            .build_extract_value(value, 0, "msg.ptr")
            .unwrap()
            .into_pointer_value();
        let len = self
            .cx
            .builder
            .build_extract_value(value, 1, "msg.len")
            .unwrap()
            .into_int_value();
        self.cx
            .builder
            .build_call(
                self.cx.libc.write,
                &[fd.into(), ptr.into(), len.into()],
                "write",
            )
            .unwrap();
    }
    /// Writes the default message for `msg` to standard error, interning it as a private global.
    fn write_static_assert_message(&mut self, msg: &AssertMessage) {
        let fd = self.cx.llvm.i32_type().const_int(2, false);
        let text = assert_message_text(msg);
        let bytes = text.as_bytes();
        let global = self.cx.module.add_global(
            self.cx.llvm.i8_type().array_type(bytes.len() as u32),
            None,
            "assert.msg",
        );
        global.set_initializer(&self.cx.llvm.const_string(bytes, false));
        global.set_linkage(inkwell::module::Linkage::Private);
        global.set_constant(true);
        let ptr = global.as_pointer_value();
        let len = self.cx.llvm.i64_type().const_int(bytes.len() as u64, false);
        self.cx
            .builder
            .build_call(
                self.cx.libc.write,
                &[fd.into(), ptr.into(), len.into()],
                "write",
            )
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn empty_function_returns_unit_as_ret_void() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir("fun f() {}");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        assert!(
            module.verify().is_ok(),
            "{}",
            module.print_to_string().to_string()
        );
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("ret void"), "{ir}");
    }

    #[test]
    fn arithmetic_lowers_to_int_add() {
        let (hir, mut tcx, _types, mir, instances) =
            lower_mir_src_release("fun f(a: i32, b: i32) -> i32 { a + b }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("add i32"), "{ir}");
    }

    fn lower_mir_src_release(
        src: &str,
    ) -> (
        crate::hir::Hir,
        crate::typeck::ty::ctx::TyCtx,
        crate::typeck::results::TypeResolutions,
        crate::mir::Mir,
        std::collections::HashMap<crate::mir::Instance, crate::mir::Body>,
    ) {
        crate::testing::clear_diagnostics();
        crate::testing::reset();
        let files: Vec<crate::ast::ParsedSrcFile> = [crate::testing::OPS_PREAMBLE, src]
            .iter()
            .map(|src| {
                let chars: Vec<char> = src.chars().collect();
                let offset = crate::testing::add_file(
                    "<test>".to_string(),
                    chars.clone(),
                    crate::driver::source::FileOrigin::User,
                );
                let tokens =
                    crate::lexer::Lexer::new(crate::testing::session(), &chars, offset).tokenize();
                crate::parser::Parser::new(crate::testing::session()).parse(&tokens, offset)
            })
            .collect();
        let ast = crate::ast::Ast::from(crate::testing::session(), files);
        let res = crate::nameres::resolve(crate::testing::session(), &ast);
        let hir = crate::hir::Hir::from(crate::testing::session(), &ast, &res);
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
            crate::driver::cli::Mode::Release,
        );
        let main = match crate::checks::crate_root_main_candidates(crate::testing::session(), &hir)
            .as_slice()
        {
            [one] => Some(*one),
            _ => None,
        };
        let instances = crate::mir::monomorphize::monomorphize(&mut tcx, &program, main);
        (hir, tcx, types, program, instances)
    }

    #[test]
    fn goto_terminator_branches_forward_to_a_block_created_up_front() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir("fun f() {}");
        let def_id = instances.values().next().unwrap().def_id;
        let unit = tcx.unit();
        let dummy_span = crate::driver::source::SrcSpan::new(0, 0);
        let body = crate::mir::Body {
            def_id,
            kind: crate::mir::BodyKind::Function,
            local_decls: vec![crate::mir::LocalDecl {
                ty: unit,
                name: None,
                span: dummy_span,
            }],
            param_count: 0,
            generics: vec![],
            basic_blocks: vec![
                crate::mir::BasicBlockData {
                    statements: vec![],
                    terminator: crate::mir::Terminator {
                        kind: crate::mir::TerminatorKind::Goto {
                            target: crate::mir::BasicBlock::from_usize(1),
                        },
                        span: dummy_span,
                    },
                },
                crate::mir::BasicBlockData {
                    statements: vec![],
                    terminator: crate::mir::Terminator {
                        kind: crate::mir::TerminatorKind::Return,
                        span: dummy_span,
                    },
                },
            ],
            span: dummy_span,
        };

        let llvm = inkwell::context::Context::create();
        let mut cx =
            super::super::ctx::CodegenCtx::new(crate::testing::session(), &hir, &llvm, "t");
        let fn_ty = cx.llvm.void_type().fn_type(&[], false);
        let function = cx.module.add_function("f", fn_ty, None);
        super::lower_body(&mut cx, &mir, &mut tcx, &body, function);

        assert!(
            cx.module.verify().is_ok(),
            "{}",
            cx.module.print_to_string().to_string()
        );
        let ir = cx.module.print_to_string().to_string();
        assert!(ir.contains("br label %bb1"), "{ir}");
        assert!(ir.contains("ret void"), "{ir}");
    }

    #[test]
    fn overflow_checked_add_yields_pair() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_mir_src_files(&[
            crate::testing::OPS_PREAMBLE,
            "fun f(a: i32, b: i32) -> i32 { a + b }",
        ]);
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        assert!(
            module
                .print_to_string()
                .to_string()
                .contains("llvm.sadd.with.overflow")
        );
    }

    #[test]
    fn a_tuple_impl_blocks_method_codegens_and_verifies() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "impl (i32, i32) { fun first(&self) -> i32 { return 0; } }
             fun f(x: (i32, i32)) -> i32 { return x.first(); }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        assert!(
            module.verify().is_ok(),
            "{}",
            module.print_to_string().to_string()
        );
    }

    #[test]
    fn switch_int_lowers_to_switch_instruction() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f(x: bool) -> i32 { if x { 1 } else { 2 } }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        assert!(module.print_to_string().to_string().contains("switch"));
    }

    #[test]
    fn direct_call_with_a_target_lowers_to_a_call_and_branch() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "fun f() -> i32 { return g(); }\nfun g() -> i32 { return 1; }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("call i32"), "{ir}");
    }

    #[test]
    fn a_reified_function_pointer_resolves_to_the_functions_own_global() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_mir_src_files(&[
            crate::testing::OPS_PREAMBLE,
            "fun f() -> fun(i32, i32) -> i32 { return add; }
             fun add(x: i32, y: i32) -> i32 { return x + y; }",
        ]);
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(
            ir.contains("{ ptr @fun.thunk.crate_add") && ir.contains(", i64 0 }"),
            "expected `add` reified as a wrapper paired with a null environment:\n{ir}"
        );
        let thunk_body = ir
            .split("define internal ")
            .find(|chunk| chunk.starts_with("i32 @fun.thunk.crate_add"))
            .expect("the wrapper is emitted alongside the function it wraps");
        assert!(
            thunk_body.contains("call i32 @crate_add"),
            "the wrapper calls `add` itself, dropping the environment it was handed:\n{ir}"
        );
    }

    #[test]
    fn struct_literal_builds_via_insert_value() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "struct Point { public x: i32, public y: i32 }
             fun f(a: i32, b: i32) -> Point { return Point { x: a, y: b }; }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("insertvalue"), "{ir}");
    }

    #[test]
    fn enum_variant_construction_stores_its_own_tag_and_payload() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "enum E { A, B: i32 }
             fun f(n: i32) -> i32 {
                 let e: E = .B(n);
                 return match e { .A => 0, .B(x) => x };
             }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        assert!(
            module.verify().is_ok(),
            "{}",
            module.print_to_string().to_string()
        );
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("insertvalue"), "{ir}");
        assert!(ir.contains("switch"), "{ir}");
    }

    #[test]
    fn tuple_literal_builds_via_insert_value() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f(a: i32, b: i32) -> (i32, i32) { return (a, b); }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("insertvalue"), "{ir}");
    }

    #[test]
    fn reading_an_enums_discriminant_widens_the_tag_to_the_locals_own_width() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "enum E { A, B }
             fun f(e: E) -> i32 { match e { .A => { return 1; } .B => { return 2; } } }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(
            ir.contains("zext i8") && ir.contains("switch i32"),
            "expected the i8 tag to be widened before the i32 switch reads it:\n{ir}"
        );
    }

    #[test]
    fn widening_int_cast_sign_extends() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f() -> i64 { let x: i8 = 1; return x as i64; }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("sext"), "{ir}");
    }

    #[test]
    fn int_to_float_cast_converts() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f() -> f64 { let x: i32 = 1; return x as f64; }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("sitofp"), "{ir}");
    }

    #[test]
    fn mixed_signedness_widening_cast_zero_extends_the_unsigned_source() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f(x: u8) -> i16 { return x as i16; }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("zext"), "{ir}");
        assert!(!ir.contains("sext"), "{ir}");
    }

    #[test]
    fn new_allocates_via_malloc_and_stores_the_operand() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f() -> iso i32 { return new 1; }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("call ptr @malloc"), "{ir}");
    }

    #[test]
    fn new_array_allocates_via_malloc_and_fills_every_slot() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f(n: usize) -> iso [u8] { return new [0_u8; n]; }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("call ptr @malloc"), "{ir}");
        assert!(ir.contains("newarray.header"), "{ir}");
    }

    #[test]
    fn malloc_is_declared_once_across_multiple_new_sites_in_one_module() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "fun f() -> iso i32 { return new 1; }
             fun g() -> iso i32 { return new 2; }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert_eq!(
            ir.matches("declare ptr @malloc").count(),
            1,
            "malloc must be declared exactly once no matter how many `new` sites reference it:\n{ir}"
        );
    }

    #[test]
    fn division_by_zero_assert_writes_and_aborts_on_failure() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_mir_src_files(&[
            crate::testing::OPS_PREAMBLE,
            "fun f(a: i32, b: i32) -> i32 { return a / b; }",
        ]);
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("call i64 @write"), "{ir}");
        assert!(ir.contains("call void @abort"), "{ir}");
        assert!(ir.contains("unreachable"), "{ir}");
    }

    #[test]
    fn narrow_enum_variant_construction_pads_to_the_widest_variants_alignment() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "enum E { A, B: i32, C: i64 }
             fun f(n: i32) -> i32 {
                 let e: E = .B(n);
                 return match e { .A => 0, .B(x) => x, .C(y) => 0 };
             }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        assert!(
            module.verify().is_ok(),
            "{}",
            module.print_to_string().to_string()
        );
        let ir = module.print_to_string().to_string();
        assert!(
            ir.contains("%enum.1 = type { i8, [7 x i8], [8 x i8] }"),
            "{ir}"
        );
        assert!(
            ir.contains("{ i8, [7 x i8], { i32 } }"),
            "constructed value's padding doesn't match the enum's real, globally-computed \
             layout:\n{ir}"
        );
        assert!(
            ir.contains("getelementptr inbounds nuw %enum.1, ptr %_3, i32 0, i32 2"),
            "{ir}"
        );
    }

    #[test]
    fn calling_through_a_function_pointer_parameter_emits_an_indirect_call() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "fun apply(f: fun(i32) -> i32, x: i32) -> i32 { return f(x); }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("call i32 %"), "{ir}");
        assert!(!ir.contains("call i32 @"), "{ir}");
    }

    #[test]
    fn a_scalar_parameter_followed_by_a_fat_one_unpacks_both_at_the_right_offsets() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f(n: i32, s: str) -> &[u8] { return s as &[u8]; }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .expect("codegen succeeds");
        assert!(
            module.verify().is_ok(),
            "{}",
            module.print_to_string().to_string()
        );
    }

    #[test]
    fn array_aggregate_builds_via_insert_value() {
        let (hir, mut tcx, _types, mir, _instances) =
            crate::testing::lower_to_mir("fun f(a: [i32; 2]) {}");
        let i32_ty = tcx.mk_prim(crate::nameres::PrimTy::I32);
        let array_ty = tcx.mk_array(i32_ty, Some(2));
        let unit = tcx.unit();
        let dummy_span = crate::driver::source::SrcSpan::new(0, 0);

        let local_decls = vec![
            crate::mir::LocalDecl {
                ty: unit,
                name: None,
                span: dummy_span,
            },
            crate::mir::LocalDecl {
                ty: i32_ty,
                name: None,
                span: dummy_span,
            },
            crate::mir::LocalDecl {
                ty: array_ty,
                name: None,
                span: dummy_span,
            },
        ];
        let param_operand = crate::mir::Operand::Copy(crate::mir::Place {
            local: crate::mir::Local::from_usize(1),
            projections: vec![],
        });
        let body = crate::mir::Body {
            def_id: instances_first_def(&hir),
            kind: crate::mir::BodyKind::Function,
            local_decls,
            param_count: 1,
            generics: vec![],
            basic_blocks: vec![crate::mir::BasicBlockData {
                statements: vec![crate::mir::Statement {
                    id: crate::mir::StatementId::from_usize(0),
                    kind: crate::mir::StatementKind::Assign(
                        crate::mir::Place {
                            local: crate::mir::Local::from_usize(2),
                            projections: vec![],
                        },
                        crate::mir::Rvalue::Aggregate(
                            Box::new(crate::mir::AggregateKind::Array),
                            vec![param_operand.clone(), param_operand],
                        ),
                    ),
                    span: dummy_span,
                }],
                terminator: crate::mir::Terminator {
                    kind: crate::mir::TerminatorKind::Return,
                    span: dummy_span,
                },
            }],
            span: dummy_span,
        };

        let llvm = inkwell::context::Context::create();
        let mut cx =
            super::super::ctx::CodegenCtx::new(crate::testing::session(), &hir, &llvm, "t");
        let i32_llvm_ty = cx.llvm.i32_type();
        let fn_ty = cx.llvm.void_type().fn_type(&[i32_llvm_ty.into()], false);
        let function = cx.module.add_function("f", fn_ty, None);
        super::lower_body(&mut cx, &mir, &mut tcx, &body, function);

        assert!(
            cx.module.verify().is_ok(),
            "{}",
            cx.module.print_to_string().to_string()
        );
        let ir = cx.module.print_to_string().to_string();
        assert!(ir.contains("insertvalue"), "{ir}");
        assert!(ir.contains("[2 x i32]"), "{ir}");
    }

    #[test]
    fn len_of_a_sized_array_place_is_a_compile_time_constant() {
        let (hir, mut tcx, _types, _mir, _instances) =
            crate::testing::lower_to_mir("fun f(a: [i32; 2]) {}");
        let i32_ty = tcx.mk_prim(crate::nameres::PrimTy::I32);
        let array_ty = tcx.mk_array(i32_ty, Some(2));
        let dummy_span = crate::driver::source::SrcSpan::new(0, 0);

        let llvm = inkwell::context::Context::create();
        let mut cx =
            super::super::ctx::CodegenCtx::new(crate::testing::session(), &hir, &llvm, "t");
        let fn_ty = cx.llvm.void_type().fn_type(&[], false);
        let function = cx.module.add_function("f", fn_ty, None);
        let entry = cx.llvm.append_basic_block(function, "entry");
        cx.builder.position_at_end(entry);

        let local = crate::mir::Local::from_usize(0);
        let locals = std::collections::HashMap::new();
        let local_decls = vec![crate::mir::LocalDecl {
            ty: array_ty,
            name: None,
            span: dummy_span,
        }];
        let place = crate::mir::Place {
            local,
            projections: vec![],
        };

        let value = {
            let mut ctx = super::BodyCodegenCtx {
                cx: &mut cx,
                mir: &_mir,
                tcx: &mut tcx,
                locals: &locals,
                local_decls: &local_decls,
            };
            ctx.lower_len(&place)
        };
        let int_val = value.into_int_value();
        assert!(int_val.is_const());
        assert_eq!(int_val.get_sign_extended_constant(), Some(2));
    }

    #[test]
    fn ref_over_a_fat_place_rebuilds_the_fat_pointer_pair() {
        let (hir, mut tcx, _types, mir, _instances) = crate::testing::lower_to_mir("fun f() {}");
        let llvm = inkwell::context::Context::create();
        let mut cx =
            super::super::ctx::CodegenCtx::new(crate::testing::session(), &hir, &llvm, "t");
        let fn_ty = cx.llvm.void_type().fn_type(&[], false);
        let function = cx.module.add_function("f", fn_ty, None);
        let entry = cx.llvm.append_basic_block(function, "entry");
        cx.builder.position_at_end(entry);

        let i32_ty = tcx.mk_prim(crate::nameres::PrimTy::I32);
        let unsized_arr = tcx.mk_array(i32_ty, None);
        let ref_ty = tcx.mk_ref(unsized_arr, crate::ast::Mutability::Immutable);

        let fat_pointer_ty = super::fat_pointer_type(&cx);
        let alloca = cx.builder.build_alloca(fat_pointer_ty, "s").unwrap();
        let field0 = cx
            .builder
            .build_struct_gep(fat_pointer_ty, alloca, 0, "p0")
            .unwrap();
        cx.builder
            .build_store(field0, cx.llvm.ptr_type(Default::default()).const_null())
            .unwrap();
        let field1 = cx
            .builder
            .build_struct_gep(fat_pointer_ty, alloca, 1, "p1")
            .unwrap();
        cx.builder
            .build_store(field1, cx.llvm.i64_type().const_int(7, false))
            .unwrap();

        let local = crate::mir::Local::from_usize(0);
        let mut locals = std::collections::HashMap::new();
        locals.insert(local, alloca);
        let local_decls = vec![crate::mir::LocalDecl {
            ty: ref_ty,
            name: None,
            span: crate::driver::source::SrcSpan::new(0, 0),
        }];
        let place = crate::mir::Place {
            local,
            projections: vec![crate::mir::Projection::Deref],
        };
        let rvalue = crate::mir::Rvalue::Ref {
            mutability: crate::ast::Mutability::Mutable,
            place,
        };

        let value = {
            let mut ctx = super::BodyCodegenCtx {
                cx: &mut cx,
                mir: &mir,
                tcx: &mut tcx,
                locals: &locals,
                local_decls: &local_decls,
            };
            ctx.lower_rvalue(ref_ty, &rvalue)
        };
        cx.builder.build_return(None).unwrap();

        assert!(
            cx.module.verify().is_ok(),
            "{}",
            cx.module.print_to_string().to_string()
        );
        assert!(value.is_struct_value());
    }

    fn instances_first_def(hir: &crate::hir::Hir) -> crate::hir::DefId {
        for def_id in hir.def_ids() {
            if let crate::hir::OwnerNode::Function(_) = hir.def(def_id) {
                return def_id;
            }
        }
        panic!("no function found");
    }

    #[test]
    fn slice_len_loads_the_length_from_the_fat_pointer() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "module core::llvm;
             public fun slice_len<T>(value: &[T]) -> usize { return 0; }
             public fun f(x: &[i32]) -> usize { return slice_len(x); }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("len_slot"), "{ir}");
        assert!(
            !ir.contains("call i64 @slice_len"),
            "the length intrinsic must not emit a call:\n{ir}"
        );
    }

    #[test]
    fn str_len_loads_the_length_from_the_fat_pointer() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "module core::llvm;
             public fun str_len(value: str) -> usize { return 0; }
             public fun f(s: str) -> usize { return str_len(s); }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("len_slot"), "{ir}");
        assert!(
            !ir.contains("call i64 @str_len"),
            "the string length intrinsic must not emit a call:\n{ir}"
        );
    }

    const MEM_INTRINSICS: &str = "module core::llvm;
         public fun swap<T>(left: &mut T, right: &mut T) { }
         public fun replace<T>(slot: &mut T, value: T) -> T { return value; }";

    const UNINIT_INTRINSICS: &[&str] = &[
        "module core::mem;
         public struct MaybeUninit<T> { }",
        "module core::llvm;
         import core::mem::MaybeUninit;
         public fun write<T>(slot: &mut MaybeUninit<T>, value: T);
         public fun read<T>(slot: &mut MaybeUninit<T>) -> T;
         public fun assume_init_ref<T>(slot: &MaybeUninit<T>) -> &T;",
        "module core::libc;
         import core::mem::MaybeUninit;
         public fun malloc<T>(count: usize) -> iso [MaybeUninit<T>];",
        "module core::util;
         import core::mem::MaybeUninit;
         import core::libc::malloc;
         import core::llvm::write;
         import core::llvm::read;
         import core::llvm::assume_init_ref;
         public fun f() {
             let buf: iso [MaybeUninit<i32>] = malloc(4);
             write(&mut buf[0], 7);
             let x = read(&mut buf[0]);
             let y: &i32 = assume_init_ref(&buf[1]);
         }",
    ];

    #[test]
    fn maybe_uninit_allocates_without_filling_the_slots() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_mir_files_as_core(UNINIT_INTRINSICS);
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("call ptr @malloc"), "{ir}");
        assert!(!ir.contains("newarray.header"), "{ir}");
    }

    #[test]
    fn mem_replace_loads_the_old_value_before_storing_the_new_one() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_mir_src_files(&[
            MEM_INTRINSICS,
            "fun f(x: &mut i32, v: i32) -> i32 { return core::llvm::replace(x, v); }",
        ]);
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("replace_old"), "{ir}");
        assert!(ir.contains("store i32"), "{ir}");
    }

    #[test]
    fn mem_swap_loads_and_stores_both_places() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_mir_src_files(&[
            MEM_INTRINSICS,
            "fun f(a: &mut i32, b: &mut i32) { core::llvm::swap(a, b); }",
        ]);
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("swap_left"), "{ir}");
        assert!(ir.contains("swap_right"), "{ir}");
    }

    #[test]
    fn a_fixed_array_reference_unsizes_to_a_slice_fat_pointer() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f(a: &[i32; 3]) -> &[i32] { return a; }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("fat0"), "{ir}");
        assert!(ir.contains("fat1"), "{ir}");
    }

    #[test]
    fn a_byte_slice_reference_unsizes_to_str_without_copying() {
        let (hir, mut tcx, _types, mir, instances) =
            crate::testing::lower_to_mir("fun f(b: &[u8]) -> str { return b; }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
    }

    #[test]
    fn a_reference_to_an_iso_field_pointee_builds_a_slice() {
        let (hir, mut tcx, _types, mir, instances) = crate::testing::lower_to_mir(
            "struct Bytes { buf: iso [u8], len: usize }
             impl Bytes { fun as_bytes(&self) -> &[u8] { return &*self.buf; } }
             fun f(b: &Bytes) -> &[u8] { return b.as_bytes(); }",
        );
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("data_ptr"), "{ir}");
        assert!(ir.contains("len_slot"), "{ir}");
    }

    #[test]
    fn float_not_equal_uses_the_unordered_predicate() {
        let (hir, mut tcx, _types, mir, instances) =
            lower_mir_src_release("fun f(a: f64, b: f64) -> bool { a != b }");
        let llvm = inkwell::context::Context::create();
        let module = super::super::codegen(
            crate::testing::session(),
            &llvm,
            &hir,
            &mut tcx,
            &mir,
            &instances,
            "t",
        )
        .unwrap();
        module.verify().unwrap();
        let ir = module.print_to_string().to_string();
        assert!(
            ir.contains("fcmp une"),
            "`!=` on floats must use the unordered predicate so `nan != nan` is true:\n{ir}"
        );
    }
}
