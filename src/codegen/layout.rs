use std::collections::HashSet;

use crate::hir::DefId;
use crate::mir::{Mir, VariantIdx};
use crate::nameres::PrimTy;
use crate::session::PointerWidth;
use crate::typeck::ty::ctx::TyCtx;
use crate::typeck::ty::{Ty, TyKind};

pub struct FieldLayout {
    pub ty: Ty,
    #[allow(dead_code)]
    pub offset: u64,
}

pub struct AdtLayout {
    pub size: u64,
    pub align: u64,
    pub fields: Vec<FieldLayout>,
    pub tag_ty: Option<TagTy>,
    pub payload_offset: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagTy {
    I8,
    I16,
    I32,
}

impl TagTy {
    fn for_variant_count(count: usize) -> TagTy {
        if count <= 1 << 8 {
            TagTy::I8
        } else if count <= 1 << 16 {
            TagTy::I16
        } else {
            TagTy::I32
        }
    }

    fn size_align(self) -> (u64, u64) {
        match self {
            TagTy::I8 => (1, 1),
            TagTy::I16 => (2, 2),
            TagTy::I32 => (4, 4),
        }
    }
}

pub fn layout_of(tcx: &mut TyCtx, mir: &Mir, ty: Ty) -> AdtLayout {
    layout_of_with(tcx, mir, ty, &mut HashSet::new())
}

fn layout_of_with(tcx: &mut TyCtx, mir: &Mir, ty: Ty, visiting: &mut HashSet<Ty>) -> AdtLayout {
    match tcx.kind(ty).clone() {
        TyKind::Tuple(elems) => layout_fields(tcx, mir, &elems, visiting),
        TyKind::Adt { def, args } => {
            if tcx.is_maybe_uninit(def) {
                // `MaybeUninit<T>` has exactly the layout of `T`; the declaration's fields are
                // deliberately empty because the value may not be initialized.
                let (size, align) = compute_size_align(tcx, mir, args[0], visiting);
                return AdtLayout {
                    size,
                    align,
                    fields: Vec::new(),
                    tag_ty: None,
                    payload_offset: 0,
                };
            }
            if !visiting.insert(ty) {
                panic!("layout_of: recursive ADT {def:?} has no finite layout");
            }
            let layout = match tcx.enum_variant_count(def) {
                Some(variant_count) => layout_enum(tcx, mir, def, &args, variant_count, visiting),
                None => {
                    let field_tys = tcx.struct_field_tys(def, &args);
                    layout_fields(tcx, mir, &field_tys, visiting)
                }
            };
            visiting.remove(&ty);
            layout
        }
        other => panic!("layout_of: {other:?} has no field-list layout"),
    }
}

pub fn layout_variant(
    tcx: &mut TyCtx,
    mir: &Mir,
    def: DefId,
    args: &[Ty],
    variant: VariantIdx,
) -> AdtLayout {
    layout_variant_with(tcx, mir, def, args, variant, &mut HashSet::new())
}

fn layout_variant_with(
    tcx: &mut TyCtx,
    mir: &Mir,
    def: DefId,
    args: &[Ty],
    variant: VariantIdx,
    visiting: &mut HashSet<Ty>,
) -> AdtLayout {
    let field_tys = tcx.variant_field_tys(def, args, variant.index());
    layout_fields(tcx, mir, &field_tys, visiting)
}

fn layout_enum(
    tcx: &mut TyCtx,
    mir: &Mir,
    def: DefId,
    args: &[Ty],
    variant_count: usize,
    visiting: &mut HashSet<Ty>,
) -> AdtLayout {
    let tag_ty = TagTy::for_variant_count(variant_count);
    let (tag_size, tag_align) = tag_ty.size_align();

    let mut payload_size = 0u64;
    let mut payload_align = 1u64;
    for index in 0..variant_count {
        let variant = VariantIdx::from_usize(index);
        let layout = layout_variant_with(tcx, mir, def, args, variant, visiting);
        payload_size = payload_size.max(layout.size);
        payload_align = payload_align.max(layout.align);
    }

    let align = tag_align.max(payload_align);
    let payload_offset = round_up(tag_size, payload_align);
    let size = round_up(payload_offset + payload_size, align);

    AdtLayout {
        size,
        align,
        fields: Vec::new(),
        tag_ty: Some(tag_ty),
        payload_offset,
    }
}

fn layout_fields(tcx: &mut TyCtx, mir: &Mir, tys: &[Ty], visiting: &mut HashSet<Ty>) -> AdtLayout {
    let mut offset = 0u64;
    let mut align = 1u64;
    let mut fields = Vec::with_capacity(tys.len());

    for &ty in tys {
        let (size, field_align) = compute_size_align(tcx, mir, ty, visiting);
        offset = round_up(offset, field_align);
        fields.push(FieldLayout { ty, offset });
        offset += size;
        align = align.max(field_align);
    }

    AdtLayout {
        size: round_up(offset, align),
        align,
        fields,
        tag_ty: None,
        payload_offset: 0,
    }
}

pub(super) fn compute_size_align(
    tcx: &mut TyCtx,
    mir: &Mir,
    ty: Ty,
    visiting: &mut HashSet<Ty>,
) -> (u64, u64) {
    match tcx.kind(ty).clone() {
        TyKind::Primitive(prim) => primitive_size_align(prim, tcx.pointer_width()),
        TyKind::Unit | TyKind::Never => (0, 1),
        TyKind::Fun { .. } => (8, 8),
        TyKind::Ref { base, .. } | TyKind::Iso(base) => {
            if is_unsized(tcx, base) {
                (16, 8)
            } else {
                (8, 8)
            }
        }
        TyKind::Dyn { .. } => (16, 8),
        TyKind::Array {
            elem,
            len: Some(len),
        } => {
            let (elem_size, elem_align) = compute_size_align(tcx, mir, elem, visiting);
            (round_up(elem_size, elem_align) * len, elem_align)
        }
        TyKind::Array { len: None, .. } => {
            unreachable!("compute_size_align: a bare unsized array cannot be a field's own type")
        }
        TyKind::Tuple(_) | TyKind::Adt { .. } => {
            let layout = layout_of_with(tcx, mir, ty, visiting);
            (layout.size, layout.align)
        }
        other => unreachable!("compute_size_align: no layout for {other:?} at codegen time"),
    }
}

fn primitive_size_align(prim: PrimTy, pointer_width: PointerWidth) -> (u64, u64) {
    match prim {
        PrimTy::I8 | PrimTy::U8 | PrimTy::Bool => (1, 1),
        PrimTy::I16 | PrimTy::U16 => (2, 2),
        PrimTy::I32 | PrimTy::U32 | PrimTy::F32 | PrimTy::Char => (4, 4),
        PrimTy::I64 | PrimTy::U64 | PrimTy::F64 => (8, 8),
        PrimTy::Usize => (pointer_width.bytes(), pointer_width.bytes()),
        PrimTy::Str => (16, 8),
    }
}

pub(super) fn is_unsized(tcx: &TyCtx, ty: Ty) -> bool {
    matches!(
        tcx.kind(ty),
        TyKind::Dyn { .. } | TyKind::Array { len: None, .. }
    )
}

fn round_up(offset: u64, align: u64) -> u64 {
    offset.div_ceil(align) * align
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hir::{Hir, OwnerNode};

    fn find_struct_def(hir: &Hir, name: &str) -> DefId {
        for def_id in hir.def_ids() {
            if let OwnerNode::Struct(struct_) = hir.def(def_id)
                && crate::testing::resolve(struct_.name.text) == name
            {
                return def_id;
            }
        }
        panic!("no struct named {name:?} found");
    }

    fn find_enum_def(hir: &Hir, name: &str) -> DefId {
        for def_id in hir.def_ids() {
            if let OwnerNode::Enum(enum_) = hir.def(def_id)
                && crate::testing::resolve(enum_.name.text) == name
            {
                return def_id;
            }
        }
        panic!("no enum named {name:?} found");
    }

    #[test]
    fn struct_fields_are_laid_out_in_declaration_order_with_padding() {
        let (hir, mut tcx, _types, mir, _instances) =
            crate::testing::lower_to_mir("struct S { a: i8, b: i32, c: i8 }\nfun f() {}");
        let def = find_struct_def(&hir, "S");
        let adt = tcx.mk_adt(def, Vec::new());
        let layout = layout_of(&mut tcx, &mir, adt);

        assert_eq!(layout.fields.len(), 3);
        assert_eq!(layout.fields[0].offset, 0);
        assert_eq!(layout.fields[1].offset, 4);
        assert_eq!(layout.fields[2].offset, 8);
        assert_eq!(layout.align, 4);
        assert_eq!(layout.size, 12);
    }

    #[test]
    fn tuple_layout_matches_struct_layout_rules() {
        let (_hir, mut tcx, _types, mir, _instances) = crate::testing::lower_to_mir("fun f() {}");
        let i8_ty = tcx.mk_prim(PrimTy::I8);
        let i32_ty = tcx.mk_prim(PrimTy::I32);
        let tuple = tcx.mk_tuple(vec![i8_ty, i32_ty]);
        let layout = layout_of(&mut tcx, &mir, tuple);

        assert_eq!(layout.fields[0].offset, 0);
        assert_eq!(layout.fields[1].offset, 4);
        assert_eq!(layout.align, 4);
        assert_eq!(layout.size, 8);
    }

    #[test]
    fn generic_struct_fields_substitute_the_concrete_type_argument() {
        let (hir, mut tcx, _types, mir, _instances) =
            crate::testing::lower_to_mir("struct Box<T> { value: T }\nfun f() {}");
        let def = find_struct_def(&hir, "Box");
        let i64_ty = tcx.mk_prim(PrimTy::I64);
        let adt = tcx.mk_adt(def, vec![i64_ty]);
        let layout = layout_of(&mut tcx, &mir, adt);

        assert_eq!(layout.fields.len(), 1);
        assert_eq!(layout.fields[0].ty, i64_ty);
        assert_eq!(layout.size, 8);
        assert_eq!(layout.align, 8);
    }

    #[test]
    fn small_enum_gets_an_i8_tag() {
        let (hir, mut tcx, _types, mir, _instances) =
            crate::testing::lower_to_mir("enum E { A, B: i32, C: { x: i64 } }\nfun f() {}");
        let def = find_enum_def(&hir, "E");
        let adt = tcx.mk_adt(def, Vec::new());
        let layout = layout_of(&mut tcx, &mir, adt);

        assert_eq!(layout.tag_ty, Some(TagTy::I8));
        assert_eq!(layout.align, 8);
        assert_eq!(layout.size, 16);
    }

    #[test]
    fn variant_layout_lays_out_only_that_variants_payload() {
        let (hir, mut tcx, _types, mir, _instances) =
            crate::testing::lower_to_mir("enum E { A, B: i32, C: { x: i64 } }\nfun f() {}");
        let def = find_enum_def(&hir, "E");

        let unit_layout = layout_variant(&mut tcx, &mir, def, &[], VariantIdx::from_usize(0));
        assert_eq!(unit_layout.size, 0);
        assert!(unit_layout.fields.is_empty());

        let tuple_layout = layout_variant(&mut tcx, &mir, def, &[], VariantIdx::from_usize(1));
        assert_eq!(tuple_layout.fields.len(), 1);
        assert_eq!(tuple_layout.size, 4);

        let record_layout = layout_variant(&mut tcx, &mir, def, &[], VariantIdx::from_usize(2));
        assert_eq!(record_layout.fields.len(), 1);
        assert_eq!(record_layout.size, 8);
    }

    #[test]
    #[should_panic(expected = "recursive ADT")]
    fn a_recursive_adt_has_no_layout() {
        use std::collections::HashMap;

        use crate::typeck::ty::adt::AdtDef;

        let mut tcx = TyCtx::new();
        let def = DefId::from_usize(1);
        let adt = tcx.mk_adt(def, Vec::new());
        tcx.set_adts(HashMap::from([(
            def,
            AdtDef::Struct {
                generics: vec![],
                fields: vec![adt],
            },
        )]));
        let mir = Mir {
            bodies: HashMap::new(),
            vtables: HashMap::new(),
            copies: Default::default(),
        };

        layout_of(&mut tcx, &mir, adt);
    }
}

#[cfg(test)]
mod tag_and_scalar_tests {
    use super::*;

    fn empty_mir() -> Mir {
        Mir {
            bodies: std::collections::HashMap::new(),
            vtables: std::collections::HashMap::new(),
            copies: Default::default(),
        }
    }

    #[test]
    fn tag_width_grows_with_the_variant_count() {
        assert_eq!(TagTy::for_variant_count(1), TagTy::I8);
        assert_eq!(TagTy::for_variant_count(256), TagTy::I8);
        assert_eq!(TagTy::for_variant_count(257), TagTy::I16);
        assert_eq!(TagTy::for_variant_count(65536), TagTy::I16);
        assert_eq!(TagTy::for_variant_count(65537), TagTy::I32);
    }

    #[test]
    fn every_tag_width_has_a_size_and_alignment() {
        assert_eq!(TagTy::I8.size_align(), (1, 1));
        assert_eq!(TagTy::I16.size_align(), (2, 2));
        assert_eq!(TagTy::I32.size_align(), (4, 4));
    }

    #[test]
    fn scalar_types_have_their_expected_size_and_alignment() {
        let mut tcx = TyCtx::new();
        let mir = empty_mir();
        let mut visiting = HashSet::new();

        let unit = tcx.unit();
        let never = tcx.never();
        let function = tcx.mk_fun(Vec::new(), None);
        let dyn_ty = tcx.mk_dyn(DefId::from_usize(1), Vec::new());
        let i16_ty = tcx.mk_prim(PrimTy::I16);
        let u16_ty = tcx.mk_prim(PrimTy::U16);
        let usize_ty = tcx.mk_prim(PrimTy::Usize);

        assert_eq!(
            compute_size_align(&mut tcx, &mir, unit, &mut visiting),
            (0, 1)
        );
        assert_eq!(
            compute_size_align(&mut tcx, &mir, never, &mut visiting),
            (0, 1)
        );
        assert_eq!(
            compute_size_align(&mut tcx, &mir, function, &mut visiting),
            (8, 8)
        );
        assert_eq!(
            compute_size_align(&mut tcx, &mir, dyn_ty, &mut visiting),
            (16, 8)
        );
        assert_eq!(
            compute_size_align(&mut tcx, &mir, i16_ty, &mut visiting),
            (2, 2)
        );
        assert_eq!(
            compute_size_align(&mut tcx, &mir, u16_ty, &mut visiting),
            (2, 2)
        );
        let pointer_width = PointerWidth::host().bytes();
        assert_eq!(
            compute_size_align(&mut tcx, &mir, usize_ty, &mut visiting),
            (pointer_width, pointer_width)
        );
    }

    #[test]
    fn an_array_rounds_each_element_up_to_its_alignment() {
        let mut tcx = TyCtx::new();
        let mir = empty_mir();
        let mut visiting = HashSet::new();
        let i8_ty = tcx.mk_prim(PrimTy::I8);
        let i32_ty = tcx.mk_prim(PrimTy::I32);
        let array = tcx.mk_array(i8_ty, Some(4));

        assert_eq!(
            compute_size_align(&mut tcx, &mir, array, &mut visiting),
            (4, 1)
        );
        assert_eq!(
            compute_size_align(&mut tcx, &mir, i32_ty, &mut visiting),
            (4, 4)
        );
    }
}
