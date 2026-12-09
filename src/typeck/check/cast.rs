use crate::nameres::PrimTy;
use crate::session::PointerWidth;

fn int_width(prim: PrimTy, pointer_width: PointerWidth) -> Option<u32> {
    match prim {
        PrimTy::I8 | PrimTy::U8 => Some(8),
        PrimTy::I16 | PrimTy::U16 => Some(16),
        PrimTy::I32 | PrimTy::U32 => Some(32),
        PrimTy::I64 | PrimTy::U64 => Some(64),
        PrimTy::Usize => Some(pointer_width.bits()),
        _ => None,
    }
}

pub(crate) fn is_lossless_cast(
    from: PrimTy,
    to: PrimTy,
    pointer_width: PointerWidth,
) -> Result<(), &'static str> {
    use PrimTy::*;

    if from == to {
        return Ok(());
    }

    if from == Str || to == Str {
        return Err("`str` cannot be cast to any primitive`");
    }

    match (from, to) {
        (f, t) if f.is_integer() && t.is_integer() => check_int_to_int(f, t, pointer_width),
        (f, t) if f.is_integer() && t.is_float() => check_int_to_float(f, t, pointer_width),
        (f, t) if f.is_float() && t.is_integer() => Err(
            "would truncate any fractional part -- there is no truncating cast here, only \
             lossless ones",
        ),

        (F32, F64) => Ok(()),
        (F64, F32) => Err("narrows to a smaller float type, which can lose precision"),

        (Bool, t) if t.is_integer() || t.is_float() => Ok(()),
        (f, Bool) if f.is_integer() || f.is_float() => {
            Err("not every value of this type is `0` or `1`")
        }

        (Char, U32 | U64 | I32 | I64 | Usize) => Ok(()),
        (Char, t) if t.is_integer() => {
            Err("a `char` can hold a codepoint as high as 0x10FFFF, wider than this type")
        }

        (U8, Char) => Ok(()),
        (f, Char) if f.is_integer() => {
            Err("not every value of this type is a valid Unicode scalar value")
        }

        (Bool, Char) | (Char, Bool) => Err("`bool` and `char` share no representation"),
        (Char, F32 | F64) | (F32 | F64, Char) => {
            Err("`char` and a floating-point type share no representation")
        }

        _ => unreachable!(
            "cast_allowed should classify every pair of primitives; missing ({from:?}, {to:?})"
        ),
    }
}

fn check_int_to_int(
    from: PrimTy,
    to: PrimTy,
    pointer_width: PointerWidth,
) -> Result<(), &'static str> {
    let from_width = int_width(from, pointer_width).expect("caller checked `from` is an integer");
    let to_width = int_width(to, pointer_width).expect("caller checked `to` is an integer");

    match (from.is_signed(), to.is_signed()) {
        (true, true) | (false, false) if from_width <= to_width => Ok(()),
        (true, true) | (false, false) => {
            Err("possible narrowing from this cast to a smaller integer type")
        }
        (false, true) if from_width < to_width => Ok(()),
        (false, true) => Err("possible overflow from this cast"),
        (true, false) => Err("possible lossy conversion from signed to unsigned integer"),
    }
}

fn check_int_to_float(
    from: PrimTy,
    to: PrimTy,
    pointer_width: PointerWidth,
) -> Result<(), &'static str> {
    let width = int_width(from, pointer_width).expect("caller checked `from` is an integer");
    match to {
        PrimTy::F32 if width <= 16 => Ok(()),
        PrimTy::F64 if width <= 32 => Ok(()),
        PrimTy::F32 | PrimTy::F64 => Err(
            "this integer type is wider than the float type's mantissa, so a large enough \
             value would round",
        ),
        _ => unreachable!("caller checked `to` is a float"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [PrimTy; 14] = [
        PrimTy::I8,
        PrimTy::I16,
        PrimTy::I32,
        PrimTy::I64,
        PrimTy::U8,
        PrimTy::U16,
        PrimTy::U32,
        PrimTy::U64,
        PrimTy::Usize,
        PrimTy::F32,
        PrimTy::F64,
        PrimTy::Bool,
        PrimTy::Char,
        PrimTy::Str,
    ];

    #[test]
    fn every_pair_of_primitives_is_classified() {
        for &from in &ALL {
            for &to in &ALL {
                let _ = is_lossless_cast(from, to, PointerWidth::host());
            }
        }
    }

    #[test]
    fn a_type_always_casts_to_itself() {
        for &prim in &ALL {
            assert!(
                is_lossless_cast(prim, prim, PointerWidth::host()).is_ok(),
                "{prim:?} as itself"
            );
        }
    }

    #[test]
    fn same_signedness_widening_is_allowed() {
        assert!(is_lossless_cast(PrimTy::I8, PrimTy::I64, PointerWidth::host()).is_ok());
        assert!(is_lossless_cast(PrimTy::U16, PrimTy::U32, PointerWidth::host()).is_ok());
    }

    #[test]
    fn same_signedness_narrowing_is_rejected() {
        assert!(is_lossless_cast(PrimTy::I64, PrimTy::I8, PointerWidth::host()).is_err());
        assert!(is_lossless_cast(PrimTy::U32, PrimTy::U16, PointerWidth::host()).is_err());
    }

    #[test]
    fn unsigned_to_strictly_wider_signed_is_allowed() {
        assert!(is_lossless_cast(PrimTy::U8, PrimTy::I16, PointerWidth::host()).is_ok());
        assert!(is_lossless_cast(PrimTy::U32, PrimTy::I64, PointerWidth::host()).is_ok());
    }

    #[test]
    fn unsigned_to_equal_width_signed_is_rejected() {
        assert!(is_lossless_cast(PrimTy::U8, PrimTy::I8, PointerWidth::host()).is_err());
        assert!(is_lossless_cast(PrimTy::U64, PrimTy::I64, PointerWidth::host()).is_err());
    }

    #[test]
    fn unsigned_to_narrower_signed_is_rejected() {
        assert!(is_lossless_cast(PrimTy::U32, PrimTy::I16, PointerWidth::host()).is_err());
    }

    #[test]
    fn signed_to_unsigned_is_always_rejected() {
        assert!(is_lossless_cast(PrimTy::I8, PrimTy::U64, PointerWidth::host()).is_err());
        assert!(is_lossless_cast(PrimTy::I64, PrimTy::U64, PointerWidth::host()).is_err());
    }

    #[test]
    fn narrow_integers_cast_to_either_float() {
        for int in [PrimTy::I8, PrimTy::I16, PrimTy::U8, PrimTy::U16] {
            assert!(
                is_lossless_cast(int, PrimTy::F32, PointerWidth::host()).is_ok(),
                "{int:?} as f32"
            );
            assert!(
                is_lossless_cast(int, PrimTy::F64, PointerWidth::host()).is_ok(),
                "{int:?} as f64"
            );
        }
    }

    #[test]
    fn thirty_two_bit_integers_cast_only_to_f64() {
        for int in [PrimTy::I32, PrimTy::U32] {
            assert!(
                is_lossless_cast(int, PrimTy::F32, PointerWidth::host()).is_err(),
                "{int:?} as f32"
            );
            assert!(
                is_lossless_cast(int, PrimTy::F64, PointerWidth::host()).is_ok(),
                "{int:?} as f64"
            );
        }
    }

    #[test]
    fn sixty_four_bit_integers_cast_to_neither_float() {
        for int in [PrimTy::I64, PrimTy::U64] {
            assert!(
                is_lossless_cast(int, PrimTy::F32, PointerWidth::host()).is_err(),
                "{int:?} as f32"
            );
            assert!(
                is_lossless_cast(int, PrimTy::F64, PointerWidth::host()).is_err(),
                "{int:?} as f64"
            );
        }
    }

    #[test]
    fn f32_widens_to_f64_but_not_back() {
        assert!(is_lossless_cast(PrimTy::F32, PrimTy::F64, PointerWidth::host()).is_ok());
        assert!(is_lossless_cast(PrimTy::F64, PrimTy::F32, PointerWidth::host()).is_err());
    }

    #[test]
    fn float_to_integer_is_always_rejected() {
        for float in [PrimTy::F32, PrimTy::F64] {
            for int in [
                PrimTy::I8,
                PrimTy::I16,
                PrimTy::I32,
                PrimTy::I64,
                PrimTy::U8,
                PrimTy::U16,
                PrimTy::U32,
                PrimTy::U64,
            ] {
                assert!(
                    is_lossless_cast(float, int, PointerWidth::host()).is_err(),
                    "{float:?} as {int:?}"
                );
            }
        }
    }

    #[test]
    fn bool_casts_to_every_numeric_type() {
        for numeric in [
            PrimTy::I8,
            PrimTy::I16,
            PrimTy::I32,
            PrimTy::I64,
            PrimTy::U8,
            PrimTy::U16,
            PrimTy::U32,
            PrimTy::U64,
            PrimTy::F32,
            PrimTy::F64,
        ] {
            assert!(
                is_lossless_cast(PrimTy::Bool, numeric, PointerWidth::host()).is_ok(),
                "bool as {numeric:?}"
            );
            assert!(
                is_lossless_cast(numeric, PrimTy::Bool, PointerWidth::host()).is_err(),
                "{numeric:?} as bool"
            );
        }
    }

    #[test]
    fn char_casts_only_to_32_or_64_bit_integers() {
        assert!(is_lossless_cast(PrimTy::Char, PrimTy::I32, PointerWidth::host()).is_ok());
        assert!(is_lossless_cast(PrimTy::Char, PrimTy::I64, PointerWidth::host()).is_ok());
        assert!(is_lossless_cast(PrimTy::Char, PrimTy::U32, PointerWidth::host()).is_ok());
        assert!(is_lossless_cast(PrimTy::Char, PrimTy::U64, PointerWidth::host()).is_ok());
        assert!(is_lossless_cast(PrimTy::Char, PrimTy::I8, PointerWidth::host()).is_err());
        assert!(is_lossless_cast(PrimTy::Char, PrimTy::I16, PointerWidth::host()).is_err());
        assert!(is_lossless_cast(PrimTy::Char, PrimTy::U8, PointerWidth::host()).is_err());
        assert!(is_lossless_cast(PrimTy::Char, PrimTy::U16, PointerWidth::host()).is_err());
    }

    #[test]
    fn only_u8_casts_to_char() {
        assert!(is_lossless_cast(PrimTy::U8, PrimTy::Char, PointerWidth::host()).is_ok());
        for int in [
            PrimTy::I8,
            PrimTy::I16,
            PrimTy::I32,
            PrimTy::I64,
            PrimTy::U16,
            PrimTy::U32,
            PrimTy::U64,
        ] {
            assert!(
                is_lossless_cast(int, PrimTy::Char, PointerWidth::host()).is_err(),
                "{int:?} as char"
            );
        }
    }

    #[test]
    fn bool_and_char_share_no_representation() {
        assert!(is_lossless_cast(PrimTy::Bool, PrimTy::Char, PointerWidth::host()).is_err());
        assert!(is_lossless_cast(PrimTy::Char, PrimTy::Bool, PointerWidth::host()).is_err());
    }

    #[test]
    fn char_and_float_share_no_representation() {
        assert!(is_lossless_cast(PrimTy::Char, PrimTy::F32, PointerWidth::host()).is_err());
        assert!(is_lossless_cast(PrimTy::F64, PrimTy::Char, PointerWidth::host()).is_err());
    }

    #[test]
    fn usize_behaves_as_an_unsigned_integer_of_the_target_pointer_width() {
        let width = PointerWidth::host();
        assert!(is_lossless_cast(PrimTy::U8, PrimTy::Usize, width).is_ok());
        assert!(is_lossless_cast(PrimTy::Usize, PrimTy::U8, width).is_err());
        if width.bits() == 64 {
            assert!(is_lossless_cast(PrimTy::U64, PrimTy::Usize, width).is_ok());
            assert!(is_lossless_cast(PrimTy::Usize, PrimTy::U64, width).is_ok());
            assert!(is_lossless_cast(PrimTy::Usize, PrimTy::I64, width).is_err());
        } else {
            assert!(is_lossless_cast(PrimTy::U64, PrimTy::Usize, width).is_err());
            assert!(is_lossless_cast(PrimTy::Usize, PrimTy::U32, width).is_ok());
            assert!(is_lossless_cast(PrimTy::U32, PrimTy::Usize, width).is_ok());
            assert!(is_lossless_cast(PrimTy::Usize, PrimTy::I32, width).is_err());
        }
    }

    #[test]
    fn usize_follows_a_32_bit_pointer_width() {
        let width = PointerWidth::from(32);
        assert!(is_lossless_cast(PrimTy::U32, PrimTy::Usize, width).is_ok());
        assert!(is_lossless_cast(PrimTy::Usize, PrimTy::U32, width).is_ok());
        assert!(is_lossless_cast(PrimTy::U64, PrimTy::Usize, width).is_err());
        assert!(is_lossless_cast(PrimTy::Usize, PrimTy::U64, width).is_ok());
        assert!(is_lossless_cast(PrimTy::Usize, PrimTy::U8, width).is_err());
        assert!(is_lossless_cast(PrimTy::Usize, PrimTy::I32, width).is_err());
    }

    #[test]
    fn str_has_no_primitive_to_primitive_cast() {
        assert!(is_lossless_cast(PrimTy::Str, PrimTy::Str, PointerWidth::host()).is_ok());
        for prim in ALL.iter().copied().filter(|&p| p != PrimTy::Str) {
            assert!(
                is_lossless_cast(PrimTy::Str, prim, PointerWidth::host()).is_err(),
                "str as {prim:?}"
            );
            assert!(
                is_lossless_cast(prim, PrimTy::Str, PointerWidth::host()).is_err(),
                "{prim:?} as str"
            );
        }
    }

    #[test]
    fn char_casts_to_usize() {
        assert!(
            is_lossless_cast(PrimTy::Char, PrimTy::Usize, PointerWidth::host()).is_ok(),
            "a `char` always fits in a `usize`"
        );
    }
}
